//! Language-server navigation for the review UI: `K` hover, `gd` definition, `gr` references.
//!
//! Servers are the reviewer's own pyright, vtsls and rust-analyzer, found on `PATH` or in
//! mason's bin directory. A pull request review runs them against a detached worktree of the
//! head commit under `~/.cache/ramo/lsp`; a local diff runs them against the working tree.

pub mod position;
pub mod rpc;
pub mod servers;
pub mod service;
pub mod uri;
pub mod worktree;

pub use position::{CursorRefusal, HeadCursor};
pub use servers::Language;
pub use service::{LspEvent, LspLocation, LspQuery, LspService, LspWorkspace};
pub use worktree::PullRequestHead;
