use super::*;

/// Local credential record for the official open-source Sign in with ChatGPT
/// token-sharing flow. Secrets are deliberately omitted from Debug output.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGptCredentials {
    pub email: Option<String>,
    pub subject: String,
    pub client_id: String,
    pub ext_agent_host_id: String,
    pub id_token: String,
    pub access_token: String,
    pub refresh_token: String,
    pub scopes: Vec<String>,
    pub expires_at_unix: u64,
}

impl std::fmt::Debug for ChatGptCredentials {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChatGptCredentials")
            .field("email", &self.email)
            .field("client_id", &self.client_id)
            .field("scopes", &self.scopes)
            .field("expires_at_unix", &self.expires_at_unix)
            .finish_non_exhaustive()
    }
}

/// Serialize credential rotation and revocation across CLI and desktop processes.
/// Keep the returned file alive until the credential transaction has finished.
pub async fn lock_chatgpt_credentials(path: &Path) -> Result<std::fs::File, ProviderError> {
    let parent = path
        .parent()
        .ok_or_else(|| ProviderError::new("ChatGPT credentials path has no parent"))?;
    #[cfg(unix)]
    let directory_result = {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
    };
    #[cfg(not(unix))]
    let directory_result = std::fs::create_dir_all(parent);
    directory_result.map_err(|error| {
        ProviderError::new(format!("cannot create credential lock directory: {error}"))
    })?;
    let lock_path = path.with_extension("lock");
    if let Ok(metadata) = std::fs::symlink_metadata(&lock_path)
        && !metadata.file_type().is_file()
    {
        return Err(ProviderError::new(
            "ChatGPT credential lock must be a regular file",
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(lock_path).map_err(|error| {
        ProviderError::new(format!("cannot open ChatGPT credential lock: {error}"))
    })?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(ProviderError::new(
                        "timed out waiting for another ChatGPT credential operation",
                    ));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => {
                return Err(ProviderError::new(format!(
                    "cannot lock ChatGPT credentials: {error}"
                )));
            }
        }
    }
}

pub(super) async fn access_token(
    client: &Client,
    path: Option<&Path>,
) -> Result<Option<String>, ProviderError> {
    let Some(path) = path else {
        return Ok(None);
    };
    let _credential_lock = lock_chatgpt_credentials(path).await?;
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        ProviderError::new(format!("cannot inspect ChatGPT credentials: {error}"))
    })?;
    if !metadata.file_type().is_file() {
        return Err(ProviderError::new(
            "ChatGPT credentials must be a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(ProviderError::new(
                "ChatGPT credentials file must be owner-only (chmod 600)",
            ));
        }
    }
    let mut credentials: ChatGptCredentials =
        serde_json::from_slice(&std::fs::read(path).map_err(|error| {
            ProviderError::new(format!("cannot read ChatGPT credentials: {error}"))
        })?)
        .map_err(|error| ProviderError::new(format!("invalid ChatGPT credentials: {error}")))?;
    if credentials.access_token.is_empty() || credentials.refresh_token.is_empty() {
        return Err(ProviderError::new(
            "ChatGPT plan is signed out; run `arabica auth chatgpt-login`",
        ));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if credentials.expires_at_unix <= now.saturating_add(60) {
        #[derive(Deserialize)]
        struct TokenResponse {
            access_token: String,
            refresh_token: String,
            expires_in: u64,
            #[serde(default)]
            scope: Option<String>,
        }
        let refresh_body = encode_form_pairs(&[
            ("grant_type", "refresh_token"),
            ("client_id", &credentials.client_id),
            ("refresh_token", &credentials.refresh_token),
            ("resource", "https://api.openai.com/v1"),
        ]);
        let response = client
            .post("https://auth.openai.com/api/accounts/oauth/token")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(refresh_body)
            .send()
            .await
            .map_err(|error| {
                ProviderError::new(format!("ChatGPT token refresh failed: {error}"))
            })?;
        let status = response.status();
        let body: Value = response.json().await.map_err(|error| {
            ProviderError::new(format!("invalid ChatGPT token response: {error}"))
        })?;
        if !status.is_success() {
            return Err(ProviderError::new(format!(
                "ChatGPT token refresh rejected (HTTP {status}); run `arabica auth chatgpt-login`"
            )));
        }
        let refreshed: TokenResponse = serde_json::from_value(body).map_err(|error| {
            ProviderError::new(format!("invalid ChatGPT token response: {error}"))
        })?;
        if let Some(scope) = refreshed.scope {
            credentials.scopes = scope.split_whitespace().map(str::to_owned).collect();
        }
        if !credentials
            .scopes
            .iter()
            .any(|scope| scope == "chatgpt.tokens.use.direct")
        {
            return Err(ProviderError::new(
                "ChatGPT plan usage permission is no longer active; run `arabica auth chatgpt-login`",
            ));
        }
        credentials.access_token = refreshed.access_token;
        credentials.refresh_token = refreshed.refresh_token;
        credentials.expires_at_unix = now.saturating_add(refreshed.expires_in);
        save_chatgpt_credentials(path, &credentials)?;
    }
    Ok(Some(credentials.access_token))
}

fn encode_form_pairs(pairs: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        serializer.append_pair(key, value);
    }
    serializer.finish()
}

fn save_chatgpt_credentials(
    path: &Path,
    credentials: &ChatGptCredentials,
) -> Result<(), ProviderError> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| ProviderError::new("ChatGPT credentials path has no parent directory"))?;
    std::fs::create_dir_all(parent).map_err(|error| {
        ProviderError::new(format!(
            "cannot create ChatGPT credentials directory: {error}"
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).map_err(
            |error| {
                ProviderError::new(format!(
                    "cannot protect ChatGPT credentials directory: {error}"
                ))
            },
        )?;
    }
    let temporary = parent.join(format!(".chatgpt-auth-{}.tmp", uuid::Uuid::now_v7()));
    let result = (|| -> Result<(), ProviderError> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(|error| {
            ProviderError::new(format!("cannot write ChatGPT credentials: {error}"))
        })?;
        serde_json::to_writer(&mut file, credentials).map_err(|error| {
            ProviderError::new(format!("cannot serialize ChatGPT credentials: {error}"))
        })?;
        file.write_all(b"\n").map_err(|error| {
            ProviderError::new(format!("cannot finish ChatGPT credentials: {error}"))
        })?;
        file.sync_all().map_err(|error| {
            ProviderError::new(format!("cannot sync ChatGPT credentials: {error}"))
        })?;
        std::fs::rename(&temporary, path).map_err(|error| {
            ProviderError::new(format!("cannot replace ChatGPT credentials: {error}"))
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn chatgpt_credential_lock_serializes_independent_handles() {
        let home =
            std::env::temp_dir().join(format!("arabica-credential-lock-{}", uuid::Uuid::now_v7()));
        let path = home.join("chatgpt-auth.json");
        let first = lock_chatgpt_credentials(&path).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(120), lock_chatgpt_credentials(&path))
                .await
                .is_err()
        );
        drop(first);
        let second = tokio::time::timeout(Duration::from_secs(2), lock_chatgpt_credentials(&path))
            .await
            .unwrap()
            .unwrap();
        drop(second);
        std::fs::remove_dir_all(home).unwrap();
    }
}
