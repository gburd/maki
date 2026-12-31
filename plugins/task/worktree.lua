-- A git worktree for one subagent, on a branch of its own. The host keeps the
-- subagent's file tools inside it, this file only makes and removes it.
--
-- Only an unchanged worktree is removed, and never by force, so git has the
-- last word. Files git ignores go with it.

local GIT_TIMEOUT_MS = 5 * 60 * 1000
local WORKTREES_DIR = "worktrees"
local BRANCH_FMT = "maki/%s"
local ID_FMT = "%x-%05x"
local NO_STATE_DIR = "no state directory to put a worktree in"
local CREATE_ERROR = "could not create a worktree: "
local BRIEF_FMT =
  "\n\nYou work in your own git worktree, %s, on branch %s. It starts from the last commit of %s, without its uncommitted changes. Edit files only in your worktree, and leave it in place when you finish."
local KEPT_FMT =
  "[The subagent worked in the git worktree %s, on branch %s. Its changes there may be uncommitted. Review and merge them, then remove the worktree.]"

local Worktree = {}

local function git(dir, ...)
  local id, start_err = maki.fn.jobstart({ "git", "-C", dir, ... })
  if not id then
    return nil, start_err
  end
  local result, wait_err = maki.fn.jobwait(id, GIT_TIMEOUT_MS)
  if not result then
    maki.fn.jobstop(id)
    return nil, wait_err
  end
  if result.exit_code ~= 0 then
    return nil, (result.stderr:gsub("%s+$", ""))
  end
  return (result.stdout:gsub("%s+$", ""))
end

local function add(tree)
  local args = { "worktree", "add", "--quiet" }
  if git(tree.repo, "rev-parse", "--verify", "--quiet", "refs/heads/" .. tree.branch) then
    table.move({ tree.path, tree.branch }, 1, 2, #args + 1, args)
  else
    local base, base_err = git(tree.repo, "rev-parse", "--verify", "HEAD")
    if not base then
      return nil, base_err
    end
    tree.base = base
    table.move({ "-b", tree.branch, tree.path, base }, 1, 4, #args + 1, args)
  end
  return git(tree.repo, table.unpack(args))
end

-- The worktree of {dir}'s repository, with `cwd` at the same place in it as
-- {dir} has in the original.
function Worktree.create(dir)
  local state = maki.env.state_dir()
  if not state then
    return nil, CREATE_ERROR .. NO_STATE_DIR
  end
  local repo, repo_err = git(dir, "rev-parse", "--show-toplevel")
  if not repo then
    return nil, CREATE_ERROR .. repo_err
  end
  local prefix, prefix_err = git(dir, "rev-parse", "--show-prefix")
  if not prefix then
    return nil, CREATE_ERROR .. prefix_err
  end
  local id = ID_FMT:format(maki.uv.gettimeofday())
  local path = maki.fs.joinpath(state, WORKTREES_DIR, id)
  local tree = {
    repo = repo,
    path = path,
    branch = BRANCH_FMT:format(id),
    cwd = prefix == "" and path or maki.fs.joinpath(path, (prefix:gsub("/$", ""))),
  }
  local _, err = add(tree)
  if err then
    return nil, CREATE_ERROR .. err
  end
  return tree
end

-- A finished subagent that changed nothing lost its worktree, and one whose
-- work was merged may have too. A resume gets it back under the same path, the
-- one its conversation knows.
function Worktree.reopen(tree)
  if maki.fs.metadata(tree.path) then
    return tree
  end
  git(tree.repo, "worktree", "prune")
  local _, err = add(tree)
  if err then
    return nil, CREATE_ERROR .. err
  end
  return tree
end

function Worktree.brief(tree)
  return BRIEF_FMT:format(tree.path, tree.branch, tree.repo)
end

-- An untracked file is work too, whatever `status.showUntrackedFiles` says.
local function remove_unchanged(tree)
  local changes = git(tree.path, "status", "--porcelain", "--untracked-files=normal")
  if changes ~= "" or git(tree.path, "rev-parse", "HEAD") ~= tree.base then
    return false
  end
  local _, err = git(tree.repo, "worktree", "remove", tree.path)
  if err then
    maki.log.warn("task: could not remove worktree " .. tree.path .. ": " .. err)
    return false
  end
  git(tree.repo, "branch", "--delete", "--quiet", tree.branch)
  return true
end

-- Removes {tree} when the subagent left it as it was. Otherwise returns the
-- note that tells the parent where the work is. A cancelled call may be dropped
-- at its next wait and lose its reply, so it keeps the worktree unseen.
function Worktree.close(tree, ctx)
  if not ctx:cancelled() then
    local ok, removed = pcall(remove_unchanged, tree)
    if ok and removed then
      return nil
    end
  end
  return KEPT_FMT:format(tree.path, tree.branch)
end

return Worktree
