//! bridge-a2a-inbound — A2A inbound transport: HTTP/SSE server, Agent Card, InboundTransport port impl.

pub mod card;
pub mod drain;
pub mod fanout;
pub(crate) mod reattach;
pub mod server;
pub mod sse;
pub(crate) mod workflow_sink;

pub use bridge_coordinator::dispatch::{BindingGuard, LocalDispatch, TaskBinding, WarmTurnGuard};
pub use bridge_coordinator::session_manager;
