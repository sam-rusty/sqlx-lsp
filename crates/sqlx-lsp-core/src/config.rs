use std::{env, fmt, path::Path};

use serde::Deserialize;
use thiserror::Error;

#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// Optional explicit URL. Environment and `.env` discovery are used when absent.
    pub database_url: Option<String>,
}

impl fmt::Debug for Settings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Settings")
            .field(
                "database_url",
                &self.database_url.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabaseUrlSource {
    Settings,
    Environment,
    DotEnv,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedDatabaseUrl {
    /// Kept private to discourage accidental credential logging.
    value: String,
    pub source: DatabaseUrlSource,
}

impl fmt::Debug for ResolvedDatabaseUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResolvedDatabaseUrl")
            .field("value", &"<redacted>")
            .field("source", &self.source)
            .finish()
    }
}

impl ResolvedDatabaseUrl {
    pub fn expose(&self) -> &str {
        &self.value
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read {path}: {source}")]
    DotEnv {
        path: String,
        #[source]
        source: dotenvy::Error,
    },
}

impl Settings {
    pub fn resolve_database_url(
        &self,
        workspace_root: Option<&Path>,
    ) -> Result<Option<ResolvedDatabaseUrl>, ConfigError> {
        if let Some(value) = self.database_url.as_deref().filter(|url| !url.is_empty()) {
            return Ok(Some(ResolvedDatabaseUrl {
                value: value.to_owned(),
                source: DatabaseUrlSource::Settings,
            }));
        }

        if let Ok(value) = env::var("DATABASE_URL")
            && !value.is_empty()
        {
            return Ok(Some(ResolvedDatabaseUrl {
                value,
                source: DatabaseUrlSource::Environment,
            }));
        }

        let Some(root) = workspace_root else {
            return Ok(None);
        };
        let path = root.join(".env");
        if !path.is_file() {
            return Ok(None);
        }

        let entries = dotenvy::from_path_iter(&path).map_err(|source| ConfigError::DotEnv {
            path: path.display().to_string(),
            source,
        })?;
        for entry in entries {
            let (key, value) = entry.map_err(|source| ConfigError::DotEnv {
                path: path.display().to_string(),
                source,
            })?;
            if key == "DATABASE_URL" && !value.is_empty() {
                return Ok(Some(ResolvedDatabaseUrl {
                    value,
                    source: DatabaseUrlSource::DotEnv,
                }));
            }
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_setting_has_priority() {
        let settings = Settings {
            database_url: Some("postgres://from-settings".into()),
        };

        let resolved = settings.resolve_database_url(None).unwrap().unwrap();
        assert_eq!(resolved.expose(), "postgres://from-settings");
        assert_eq!(resolved.source, DatabaseUrlSource::Settings);
    }

    #[test]
    fn debug_output_redacts_database_credentials() {
        let settings = Settings {
            database_url: Some("postgres://user:secret@example.com/database".into()),
        };
        let resolved = settings.resolve_database_url(None).unwrap().unwrap();

        for output in [format!("{settings:?}"), format!("{resolved:?}")] {
            assert!(output.contains("<redacted>"));
            assert!(!output.contains("secret"));
            assert!(!output.contains("example.com"));
        }
    }
}
