//! Server state shared by the HTTP, WebSocket, and chat paths.
//!
//! It lives in a leaf module so `chat` and future handler modules depend on a
//! state type, not on the crate root.

use crate::ai::AiConfig;
use crate::dict::Dict;
use std::sync::Arc;
use tokio::sync::{broadcast, Semaphore};

pub(crate) struct AppState {
    /// Shared so a handler can move one dictionary onto the blocking pool while
    /// the async worker keeps serving other requests.
    pub(crate) dicts: Vec<Arc<Dict>>,
    pub(crate) tx: broadcast::Sender<String>,
    /// Ceiling on in-flight conversations. An abandoned request keeps a
    /// blocking thread until the provider timeout, so the count is capped
    /// rather than queued.
    pub(crate) ai_slots: Arc<Semaphore>,
    /// Loaded once from --ai-config or the default file, then overridden by
    /// PREV_AI_* environment variables.
    pub(crate) ai_config: Option<AiConfig>,
}
