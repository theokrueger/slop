use std::sync::Arc;

use axum::{Router, routing::get};

use crate::{panel, proxy, state::AppState};

/// Build the HTTP router: the panel owns `/` when it is enabled, and every
/// other request goes to the proxy (which returns 404 when no group matches).
pub fn router(state: Arc<AppState>) -> Router {
    let mut app = Router::new();
    if state.panel.is_some() {
        app = app.route("/", get(panel::handler));
    }
    app.fallback(proxy::handler).with_state(state)
}
