/** Built-in default naming rules mirrored from `crates/yi-agentd/src/gitops.rs`. */
export const DEFAULT_SESSION_NAMING_PROMPT =
  "Write a concise session title (<= 40 characters, max 80) in the user's language summarizing the core task or question, without filler words or trailing punctuation.";

export const DEFAULT_WORKTREE_NAMING_PROMPT =
  'Use Conventional Branch format "<type>/<slug>" where <type> is one of feat, fix, refactor, docs, chore, perf, test (feat for new features, fix for bug fixes or troubleshooting, refactor for cleanup or optimization, docs for documentation, chore for maintenance/build/deps), and <slug> is 2 to 5 concise lowercase English kebab-case words summarizing the task (e.g. feat/custom-naming-prompt, fix/login-timeout).';

export const MAX_CUSTOM_NAMING_PROMPT_CHARS = 1000;
