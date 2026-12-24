//! Pages that installed plugins show beside the conversation.

use crate::channel::BoxFuture;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PluginLens {
    pub plugin: String,
    pub title: String,
}

/// The lenses of the running plugins. The shell knows nothing about what one shows.
pub trait PluginLenses: Send + Sync {
    fn list(&self) -> Vec<PluginLens>;
    /// The page as it is now, `{"nodes": [...]}`, or why there is none.
    fn open(&self, plugin: &str, locale: &str) -> BoxFuture<'static, Result<serde_json::Value, String>>;
}
