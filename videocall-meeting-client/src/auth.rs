/*
 * Copyright 2025 Security Union LLC
 *
 * Licensed under either of
 *
 * * Apache License, Version 2.0
 *   (http://www.apache.org/licenses/LICENSE-2.0)
 * * MIT license
 *   (http://opensource.org/licenses/MIT)
 *
 * at your option.
 */

//! Authentication and session endpoints: `/login/providers`, `/session`,
//! `/profile`, `/logout`.

use videocall_meeting_types::login::{LoginProvidersResponse, LOGIN_PROVIDERS_PATH};
use videocall_meeting_types::responses::ProfileResponse;

use crate::error::ApiError;
use crate::{parse_api_response, parse_status_only, MeetingApiClient};

impl MeetingApiClient {
    /// The ways to sign in, in the order the server lists them.
    ///
    /// Calls `GET /login/providers`, which needs no session. Start a login
    /// for one by navigating the browser to
    /// `{base}/login?provider=<name>&returnTo=<url>`.
    pub async fn login_providers(&self) -> Result<LoginProvidersResponse, ApiError> {
        let response = self.login_providers_request().send().await?;
        let status = response.status().as_u16();
        if status != 200 {
            let body = response.text().await.unwrap_or_default();
            return Err(ApiError::ServerError { status, body });
        }
        Ok(response.json().await?)
    }

    /// Unauthenticated by design: the list is public and the same for everyone.
    fn login_providers_request(&self) -> reqwest::RequestBuilder {
        self.http.get(self.url(LOGIN_PROVIDERS_PATH))
    }

    /// Check whether the current session is valid.
    ///
    /// Calls `GET /session`. Returns `Ok(())` if authenticated, or
    /// [`ApiError::NotAuthenticated`] if the session JWT is missing/expired.
    pub async fn check_session(&self) -> Result<(), ApiError> {
        let response = self.get("/session").send().await?;
        parse_status_only(response).await
    }

    /// Get the authenticated user's profile.
    ///
    /// Calls `GET /profile` and returns the email and display name from the
    /// session JWT claims.
    pub async fn get_profile(&self) -> Result<ProfileResponse, ApiError> {
        let response = self.get("/profile").send().await?;
        parse_api_response(response).await
    }

    /// Log out by clearing the session cookie on the server.
    ///
    /// Calls `GET /logout`. After this, subsequent requests will return 401.
    pub async fn logout(&self) -> Result<(), ApiError> {
        let response = self.get("/logout").send().await?;
        parse_status_only(response).await
    }
}

#[cfg(test)]
mod tests {
    use crate::{AuthMode, MeetingApiClient};

    #[test]
    fn login_providers_is_an_unauthenticated_get() {
        let client = MeetingApiClient::new(
            "https://api.example.com/",
            AuthMode::Bearer("secret".to_string()),
        );
        let request = client.login_providers_request().build().unwrap();
        assert_eq!(request.method(), reqwest::Method::GET);
        assert_eq!(
            request.url().as_str(),
            "https://api.example.com/login/providers"
        );
        assert!(request
            .headers()
            .get(reqwest::header::AUTHORIZATION)
            .is_none());
    }
}
