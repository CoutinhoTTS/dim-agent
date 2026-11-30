//! The tree's operations as the flow tests drive them.
//!
//! The tree is the owner of a Session's lines, and these calls are its own
//! operations. They are a test binding: the flow tests describe product
//! behaviour, and they read and change a Session's lines the way the App
//! Server now does, through the tree rather than a facade.
use super::{CreateLine, TimelineTree, never_cancelled};
use dim_agent_runtime::{
    BoxFuture, BranchDirectory, BranchDirectoryEntry, BranchDirectoryState, BranchOptions, Result,
    Session, TimelineInfo,
};
use dim_agent_types::BranchSource;

/// The Session's tree, which owns its lines.
pub fn tree(session: &Session) -> Result<std::sync::Arc<TimelineTree>> {
    session.session_service::<TimelineTree>()
}

/// The tree's operations, under the names the tests and the App Server read
/// by: a line is created, read, ended and made default through the tree.
pub trait SessionTreeExt {
    fn branch(
        &self,
        parent: String,
        at: u64,
        options: BranchOptions,
    ) -> BoxFuture<'_, Result<String>>;
    fn branch_with_admission(
        &self,
        parent: String,
        at: u64,
        options: BranchOptions,
        admission: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<String>>;
    fn branches(&self) -> Vec<TimelineInfo>;
    fn directory(&self) -> Vec<BranchDirectoryEntry>;
    fn complete_directory(&self) -> BranchDirectory;
    fn default_and_directory(&self) -> (String, Vec<BranchDirectoryEntry>);
    fn default_branch(&self) -> Result<String>;
    fn ended_head(&self, line: &str) -> Option<u64>;
    fn end_branch(&self, line: &str, source: BranchSource) -> BoxFuture<'_, Result<()>>;
    fn set_default_branch(
        &self,
        line: &str,
        source: BranchSource,
    ) -> BoxFuture<'_, Result<String>>;
}

impl SessionTreeExt for Session {
    fn branch(
        &self,
        parent: String,
        at: u64,
        options: BranchOptions,
    ) -> BoxFuture<'_, Result<String>> {
        self.branch_with_admission(parent, at, options, tokio_util::sync::CancellationToken::new())
    }
    fn branch_with_admission(
        &self,
        parent: String,
        at: u64,
        options: BranchOptions,
        _admission: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            tree(self)?
                .create(
                    CreateLine {
                        parent,
                        at,
                        options,
                        open: None,
                    },
                    never_cancelled(),
                )
                .await
        })
    }
    fn branches(&self) -> Vec<TimelineInfo> {
        self.directory()
            .into_iter()
            .map(|entry| entry.info)
            .collect()
    }
    fn directory(&self) -> Vec<BranchDirectoryEntry> {
        self.complete_directory().lines
    }
    fn complete_directory(&self) -> BranchDirectory {
        tree(self).map(|tree| tree.directory()).unwrap_or(BranchDirectory {
            default: String::new(),
            lines: vec![],
        })
    }
    fn default_and_directory(&self) -> (String, Vec<BranchDirectoryEntry>) {
        let directory = self.complete_directory();
        (directory.default, directory.lines)
    }
    fn default_branch(&self) -> Result<String> {
        Ok(self.complete_directory().default)
    }
    fn ended_head(&self, line: &str) -> Option<u64> {
        tree(self)
            .ok()?
            .line(line.to_owned())
            .ok()
            .filter(|entry| entry.state == BranchDirectoryState::Ended)
            .map(|entry| entry.head)
    }
    fn end_branch(&self, line: &str, source: BranchSource) -> BoxFuture<'_, Result<()>> {
        let line = line.to_owned();
        Box::pin(async move { tree(self)?.end(line, source, None).await })
    }
    fn set_default_branch(
        &self,
        line: &str,
        source: BranchSource,
    ) -> BoxFuture<'_, Result<String>> {
        let line = line.to_owned();
        Box::pin(async move { tree(self)?.set_default(line, source).await })
    }
}
