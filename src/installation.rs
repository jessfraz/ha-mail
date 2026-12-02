use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::sync::RwLock;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupStatus {
    Complete,
    AppOnly,
    Missing,
    Outdated,
    #[default]
    Unavailable,
    Standalone,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BackupReport {
    pub status: BackupStatus,
    pub last_backup: Option<i64>,
}
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PresenceReport {
    pub version: String,
    pub backup: BackupReport,
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub property_review: bool,
    #[serde(default)]
    pub utility_review: bool,
}
#[derive(Serialize, Deserialize, JsonSchema)]
pub struct InstallationReport {
    pub version: String,
    pub integration_connected: bool,
    #[serde(default)]
    pub utility_review: bool,
    pub property_review: bool,
    pub backup: BackupReport,
}
struct Presence {
    at: i64,
    backup: BackupReport,
    owner_id: Option<String>,
    property_review: bool,
    utility_review: bool,
}
impl Presence {
    fn is_current(&self) -> bool {
        OffsetDateTime::now_utc()
            .unix_timestamp()
            .saturating_sub(self.at)
            < 180
    }
}

#[derive(Default)]
pub struct Installation {
    presence: RwLock<Option<Presence>>,
}
impl Installation {
    pub async fn report(&self) -> InstallationReport {
        let presence = self.presence.read().await;
        let current = presence.as_ref().filter(|presence| presence.is_current());
        InstallationReport {
            version: env!("CARGO_PKG_VERSION").into(),
            integration_connected: current.is_some(),
            utility_review: current.is_some_and(|presence| presence.utility_review),
            property_review: current.is_some_and(|presence| presence.property_review),
            backup: current
                .map(|presence| presence.backup.clone())
                .unwrap_or_default(),
        }
    }
    pub async fn is_owner(&self, id: &str) -> bool {
        self.presence.read().await.as_ref().is_some_and(|presence| {
            presence.is_current() && presence.owner_id.as_deref() == Some(id)
        })
    }
    pub async fn record(&self, report: PresenceReport) -> Result<(), crate::error::Error> {
        if report
            .owner_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.len() > 197 || id.chars().any(char::is_control))
            || report.version.len() > 40
            || semver::Version::parse(&report.version).is_err()
            || report
                .backup
                .last_backup
                .is_some_and(|at| at < 0 || at > OffsetDateTime::now_utc().unix_timestamp() + 60)
        {
            return Err(crate::error::Error::Invalid("invalid integration report"));
        }
        *self.presence.write().await = Some(Presence {
            at: OffsetDateTime::now_utc().unix_timestamp(),
            backup: report.backup,
            owner_id: report.owner_id,
            property_review: report.property_review,
            utility_review: report.utility_review,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::installation::{BackupReport, Installation, Presence, PresenceReport};
    use time::OffsetDateTime;

    #[tokio::test]
    async fn instruction_owner_expires_with_the_integration_presence_lease() {
        let installation = Installation::default();
        assert!(!installation.is_owner("example-owner").await);
        installation
            .record(PresenceReport {
                version: env!("CARGO_PKG_VERSION").into(),
                backup: BackupReport::default(),
                owner_id: Some("example-owner".into()),
                property_review: true,
                utility_review: false,
            })
            .await
            .unwrap();
        assert!(installation.is_owner("example-owner").await);
        assert!(installation.report().await.property_review);
        assert!(!installation.is_owner("example-admin").await);
        *installation.presence.write().await = Some(Presence {
            at: OffsetDateTime::now_utc().unix_timestamp() - 180,
            backup: BackupReport::default(),
            owner_id: Some("example-owner".into()),
            property_review: true,
            utility_review: false,
        });
        assert!(!installation.is_owner("example-owner").await);
        assert!(!installation.report().await.integration_connected);
        assert!(!installation.report().await.property_review);
        let legacy: PresenceReport = serde_json::from_str(
            r#"{"version":"0.3.0","backup":{"status":"unavailable","last_backup":null}}"#,
        )
        .unwrap();
        installation.record(legacy).await.unwrap();
        assert!(!installation.is_owner("example-owner").await);
    }

    #[tokio::test]
    async fn timestamp_backup_reports_keep_the_sixty_second_future_allowance() {
        let installation = Installation::default();
        for delta in [0, 60, 61] {
            let mut checked = false;
            // Retry only if the real clock crossed a second while recording;
            // otherwise a valid +61 report could become +60 during the call.
            for _ in 0..8 {
                let now = OffsetDateTime::now_utc().unix_timestamp();
                let result = installation
                    .record(PresenceReport {
                        version: env!("CARGO_PKG_VERSION").into(),
                        backup: BackupReport {
                            last_backup: Some(now + delta),
                            ..Default::default()
                        },
                        owner_id: None,
                        property_review: false,
                        utility_review: false,
                    })
                    .await;
                if OffsetDateTime::now_utc().unix_timestamp() != now {
                    continue;
                }
                if delta <= 60 {
                    result.unwrap();
                    assert_eq!(
                        installation.report().await.backup.last_backup,
                        Some(now + delta)
                    );
                } else {
                    assert!(matches!(
                        result,
                        Err(crate::error::Error::Invalid("invalid integration report"))
                    ));
                }
                checked = true;
                break;
            }
            assert!(checked, "clock did not stay within one second");
        }
        for at in [-1, i64::MAX] {
            assert!(
                installation
                    .record(PresenceReport {
                        version: env!("CARGO_PKG_VERSION").into(),
                        backup: BackupReport {
                            last_backup: Some(at),
                            ..Default::default()
                        },
                        owner_id: None,
                        property_review: false,
                        utility_review: false,
                    })
                    .await
                    .is_err()
            );
        }
    }
}
