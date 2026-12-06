use crate::{Result, error::Error, revision::content_revision, validation::branch_name};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Settings {
    pub git_name: String,
    pub git_email: String,
    pub pr_base: String,
    pub migration_branch: String,
    #[serde(deserialize_with = "null_default")]
    pub protected: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    pub env: BTreeMap<String, String>,
    #[serde(deserialize_with = "null_default")]
    pub tasks: BTreeMap<String, String>,
    /// The revision returned by GET, omitted from persisted content and its hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Required by new clients on PUT to reject stale settings updates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<String>,
}

fn null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            git_name: String::new(),
            git_email: String::new(),
            pr_base: "main".into(),
            migration_branch: "migration".into(),
            protected: vec!["main".into(), "master".into()],
            env: BTreeMap::new(),
            tasks: BTreeMap::new(),
            revision: None,
            expected_revision: None,
        }
    }
}

impl Settings {
    pub fn validate(&mut self) -> Result<()> {
        if !branch_name(&self.pr_base)
            || !branch_name(&self.migration_branch)
            || self.protected.iter().any(|b| !branch_name(b))
        {
            return Err(Error::InvalidInput(
                "branch rules require valid branch names".into(),
            ));
        }
        if self.pr_base == self.migration_branch
            || matches!(self.migration_branch.as_str(), "main" | "master")
        {
            return Err(Error::InvalidInput(
                "migration branch must be separate from the PR target and main/master".into(),
            ));
        }
        let mut names = BTreeSet::new();
        for (name, value) in &self.env {
            let normalized = name.to_ascii_uppercase();
            if name.is_empty()
                || !name.bytes().enumerate().all(|(i, b)| {
                    b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit())
                })
                || normalized.starts_with("WFY_")
                || normalized.starts_with("GIT_")
                || matches!(normalized.as_str(), "HOME" | "LD_PRELOAD" | "BASH_ENV")
                || value.contains('\0')
                || !names.insert(normalized)
            {
                return Err(Error::InvalidInput(format!(
                    "environment variable {name} is reserved, duplicated, or invalid"
                )));
            }
        }
        let mut seen = BTreeSet::new();
        self.protected
            .extend(["main".to_owned(), "master".to_owned()]);
        self.protected.retain(|name| seen.insert(name.clone()));
        Ok(())
    }

    pub fn persisted(&self) -> Self {
        Self {
            revision: None,
            expected_revision: None,
            ..self.clone()
        }
    }

    pub fn content_revision(&self) -> Result<String> {
        Ok(content_revision(serde_json::to_vec(&self.persisted())?))
    }

    pub fn response(&self) -> Result<Self> {
        Ok(Self {
            revision: Some(self.content_revision()?),
            ..self.persisted()
        })
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Request {
    pub project: String,
    pub name: String,
    pub url: String,
    pub path: String,
    pub content: String,
    pub revision: String,
    pub action: String,
    pub branch: String,
    pub message: String,
    pub paths: Vec<String>,
    pub target: String,
    pub approved: bool,
    pub title: String,
    pub body: String,
    pub kind: String,
    pub id: String,
    pub command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub name: String,
    pub branch: String,
    pub migration: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub directory: bool,
    pub size: u64,
    pub modified: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryItem {
    pub id: String,
    pub project: String,
    pub path: String,
    pub deleted: u64,
    pub directory: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_settings_and_revision_are_compatible() {
        let mut settings: Settings = serde_json::from_str(r#"{"gitName":"Ada","gitEmail":"a@example.com","prBase":"main","migrationBranch":"migration","protected":[],"env":{},"tasks":{}}"#).unwrap();
        settings.validate().unwrap();
        let revision = settings.content_revision().unwrap();
        let response = settings.response().unwrap();
        assert_eq!(response.content_revision().unwrap(), revision);
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["gitName"], "Ada");
        assert!(json.get("expectedRevision").is_none());
        assert!(settings.protected.contains(&"main".to_owned()));
    }
    #[test]
    fn rejects_unknown_and_reserved_settings() {
        assert!(serde_json::from_str::<Settings>(r#"{"gitNmae":"oops"}"#).is_err());
        let mut settings = Settings::default();
        settings.env.insert("git_config_count".into(), "1".into());
        assert!(settings.validate().is_err());
    }
    #[test]
    fn branch_settings_preserve_host_policy() {
        for (pr_base, migration_branch) in [
            ("", "migration"),
            ("main", ""),
            ("main", "main"),
            ("develop", "master"),
            ("develop", "develop"),
            ("bad..branch", "migration"),
        ] {
            let mut settings = Settings {
                pr_base: pr_base.into(),
                migration_branch: migration_branch.into(),
                ..Settings::default()
            };
            assert!(settings.validate().is_err());
        }
        let mut settings = Settings {
            protected: vec!["release".into(), "release".into(), "main".into()],
            ..Settings::default()
        };
        settings.validate().unwrap();
        assert_eq!(settings.protected, ["release", "main", "master"]);
        settings.protected.push("bad.lock".into());
        assert!(settings.validate().is_err());
    }
    #[test]
    fn environment_settings_reject_reserved_names_and_invalid_values() {
        for name in [
            "WFY_TOKEN",
            "GIT_CONFIG",
            "HOME",
            "LD_PRELOAD",
            "BASH_ENV",
            "1INVALID",
            "INVALID=NAME",
            "",
            "git_config",
        ] {
            let mut settings = Settings::default();
            settings.env.insert(name.into(), "value".into());
            assert!(settings.validate().is_err(), "accepted {name:?}");
        }
        let mut settings = Settings::default();
        settings.env.insert("CUSTOM".into(), "value\0tail".into());
        assert!(settings.validate().is_err());
        settings.env.insert("CUSTOM".into(), "value".into());
        settings.validate().unwrap();
        settings.env.insert("custom".into(), "other".into());
        assert!(settings.validate().is_err());
    }
    #[test]
    fn legacy_null_collections_are_loaded() {
        let settings: Settings =
            serde_json::from_str(r#"{"protected":null,"env":null,"tasks":null}"#).unwrap();
        assert!(settings.tasks.is_empty());
        assert!(settings.env.is_empty());
    }
}
