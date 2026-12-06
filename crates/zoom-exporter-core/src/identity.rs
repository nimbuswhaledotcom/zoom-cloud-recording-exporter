use serde::{Deserialize, Serialize};

use crate::error::{ExporterError, Result};

/// Non-secret Zoom identity fields used for display and stable asset identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoomIdentity {
    pub zoom_user_id: String,
    pub account_id: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
}

impl ZoomIdentity {
    /// Parse the non-secret fields from a Zoom `GET /users/me` response.
    pub fn from_user_json(value: &serde_json::Value) -> Result<Self> {
        let zoom_user_id = value
            .get("id")
            .and_then(|value| value.as_str())
            .ok_or_else(|| {
                ExporterError::InvalidTokenResponse("Zoom user response is missing id".into())
            })?
            .to_owned();
        let account_id = value
            .get("account_id")
            .and_then(|value| value.as_str())
            .ok_or_else(|| {
                ExporterError::InvalidTokenResponse(
                    "Zoom user response is missing account_id".into(),
                )
            })?
            .to_owned();
        let display_name = value
            .get("display_name")
            .and_then(|value| value.as_str())
            .map(str::to_owned)
            .or_else(|| {
                let first = value
                    .get("first_name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let last = value
                    .get("last_name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let combined = format!("{first} {last}").trim().to_owned();
                if combined.is_empty() {
                    None
                } else {
                    Some(combined)
                }
            });
        let email = value
            .get("email")
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        Ok(Self {
            zoom_user_id,
            account_id,
            display_name,
            email,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_identity_fields() {
        let identity = ZoomIdentity::from_user_json(&serde_json::json!({
            "id": "zoom-user-1",
            "account_id": "account-1",
            "display_name": "Ada Lovelace",
            "email": "ada@example.com"
        }))
        .unwrap();
        assert_eq!(identity.zoom_user_id, "zoom-user-1");
        assert_eq!(identity.account_id, "account-1");
        assert_eq!(identity.display_name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(identity.email.as_deref(), Some("ada@example.com"));
    }

    #[test]
    fn falls_back_to_first_and_last_name() {
        let identity = ZoomIdentity::from_user_json(&serde_json::json!({
            "id": "zoom-user-1",
            "account_id": "account-1",
            "first_name": "Ada",
            "last_name": "Lovelace"
        }))
        .unwrap();
        assert_eq!(identity.display_name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(identity.email, None);
    }

    #[test]
    fn rejects_missing_id() {
        let error = ZoomIdentity::from_user_json(&serde_json::json!({
            "account_id": "account-1"
        }))
        .unwrap_err();
        assert!(matches!(error, ExporterError::InvalidTokenResponse(_)));
    }

    #[test]
    fn rejects_missing_account_id() {
        let error = ZoomIdentity::from_user_json(&serde_json::json!({
            "id": "zoom-user-1"
        }))
        .unwrap_err();
        assert!(matches!(error, ExporterError::InvalidTokenResponse(_)));
    }
}
