//! FlexAuth extractor: unified auth for /rest endpoints.
//!
//! Previously also hosted the /auth/login navidrome-style sessions; that
//! surface was removed (OpenSubsonic-only client surface, no navidrome
//! login advertisement).

use crate::error::FugueError;
use crate::proxy::backend::AuthSource;
use crate::state::AppState;
use crate::subsonic::auth::AuthenticatedUser;

pub struct FlexAuth {
    pub username: String,
    pub auth_source: AuthSource,
}

impl axum::extract::FromRequestParts<AppState> for FlexAuth {
    type Rejection = FugueError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let sub =
            <AuthenticatedUser as axum::extract::FromRequestParts<AppState>>::from_request_parts(
                parts, state,
            )
            .await?;
        Ok(FlexAuth {
            auth_source: sub.auth_source(),
            username: sub.username,
        })
    }
}

impl FlexAuth {
    pub fn auth_source(&self) -> AuthSource {
        self.auth_source.clone()
    }
}
