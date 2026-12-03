//! The wire identity shared by Mail and applications that retain scan evidence.
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::{NonNilUuid, Uuid};

/// Identifies a scan at a specific mailbox revision. New references require a
/// non-nil UUID. Property uses the UUID specialization for its older evidence format.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ScanReference", bound = "")]
pub struct ScanReference<Mailbox: Into<Uuid> = NonNilUuid> {
    #[schemars(with = "Uuid")]
    pub instance_id: Mailbox,
    pub item_id: MailItemId,
    pub revision: ScanRevision,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
pub struct MailItemId(#[schemars(regex(pattern = "^[A-Za-z0-9_-]{1,200}$"))] String);

impl MailItemId {
    pub fn is_valid(value: &str) -> bool {
        (1..=200).contains(&value.len())
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for MailItemId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if Self::is_valid(&value) {
            Ok(Self(value))
        } else {
            Err("invalid Mail item ID")
        }
    }
}

impl fmt::Display for MailItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Mail stores revisions as positive signed SQLite integers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "i64")]
pub struct ScanRevision(#[schemars(range(min = 1))] i64);

impl ScanRevision {
    pub fn get(self) -> i64 {
        self.0
    }
}

impl TryFrom<i64> for ScanRevision {
    type Error = &'static str;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        if value > 0 {
            Ok(Self(value))
        } else {
            Err("invalid Mail scan revision")
        }
    }
}

impl fmt::Display for ScanRevision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
