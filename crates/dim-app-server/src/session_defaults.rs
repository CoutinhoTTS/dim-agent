//! `session-defaults`: the model and the permission a **new** Session starts
//! with, persisted across restarts.
//!
//! A Session keeps the model and policy it adopted: `session.model.update`
//! and `session.permission.update` change that Session alone, and a later
//! `session.attach` reports its own values. This source holds the other half
//! of the rule: the last explicit selection becomes the default for the
//! Sessions created afterwards, so a client's composer starts where the user
//! left off.
//!
//! The source is a declared Settings document, so `settings.read` /
//! `settings.update {source: "session-defaults"}` read and write it like any
//! other: clients own the defaults, the App Server owns what a Session does
//! with them. A document that names no model or no preset leaves the process
//! defaults (`--model-config` / `--fun-providers` and
//! `session_defaults.permission_policy`) in place.
use crate::settings::{
    ReadUser, ReplaceUser, Settings, SettingsFaceError, SettingsScope, SourceDeclaration,
};
use dim_agent_runtime::Names;
use dim_agent_types::{ModelId, PermissionPreset};
use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, Key, TypeKey};
use rutis::{Ctx, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The source name, as `settings.read` and `settings.update` name it.
pub(crate) const SOURCE: &str = "session-defaults";
/// The document file under the settings root.
const USER_FILE: &str = "session-defaults.json";
/// How many times one remember re-reads a document that moved under it.
const REMEMBER_ATTEMPTS: usize = 3;

fn source_declaration() -> SourceDeclaration {
    SourceDeclaration {
        source: SOURCE.into(),
        user_file: USER_FILE.into(),
        project_file: None,
        schema: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "model": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["providerId", "modelId"],
                    "properties": {
                        "providerId": { "type": "string", "minLength": 1 },
                        "modelId": { "type": "string", "minLength": 1 }
                    }
                },
                "permissionPreset": {
                    "type": "string",
                    "enum": ["read-only", "workspace-write", "full-access"]
                }
            }
        }),
        user_only: Vec::new(),
    }
}

/// The stored document. Absent members mean "keep the process default".
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Document {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<ModelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    permission_preset: Option<PermissionPreset>,
}

/// The defaults a new Session applies on top of the process ones.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Defaults {
    pub model: Option<ModelId>,
    pub permission_preset: Option<PermissionPreset>,
}

impl From<Document> for Defaults {
    fn from(document: Document) -> Self {
        Self {
            model: document.model,
            permission_preset: document.permission_preset,
        }
    }
}

/// Reads the stored defaults. A missing document, or a Settings service this
/// entry does not have, is `Defaults::default()`: the process defaults stay.
pub(crate) async fn read(settings: Option<&Arc<Settings>>, cancel: &CancellationToken) -> Defaults {
    let Some(settings) = settings else {
        return Defaults::default();
    };
    let request = ReadUser {
        source: SOURCE.into(),
        scope: SettingsScope::User,
    };
    let stopped = cancel.clone();
    match settings
        .read_user(
            request,
            dim_agent_capabilities::host::cancelled_on(&stopped),
        )
        .await
    {
        Ok(snapshot) => match serde_json::from_value::<Document>(snapshot.document) {
            Ok(document) => document.into(),
            Err(error) => {
                tracing::warn!(%error, "session defaults document was not readable");
                Defaults::default()
            }
        },
        Err(SettingsFaceError::UnknownSource) => Defaults::default(),
        Err(error) => {
            tracing::warn!(%error, "session defaults were not readable");
            Defaults::default()
        }
    }
}

/// Remembers `model` as the default for the Sessions created afterwards.
pub(crate) async fn remember_model(
    settings: Option<&Arc<Settings>>,
    model: &ModelId,
    cancel: &CancellationToken,
) {
    remember(settings, cancel, |document| {
        if document.model.as_ref() == Some(model) {
            return false;
        }
        document.model = Some(model.clone());
        true
    })
    .await;
}

/// Remembers `preset` as the default for the Sessions created afterwards.
pub(crate) async fn remember_permission(
    settings: Option<&Arc<Settings>>,
    preset: PermissionPreset,
    cancel: &CancellationToken,
) {
    remember(settings, cancel, |document| {
        if document.permission_preset == Some(preset) {
            return false;
        }
        document.permission_preset = Some(preset);
        true
    })
    .await;
}

/// Drops the stored model, so the process default applies again: the catalog
/// no longer offers it, and every new Session would fail to resolve it.
pub(crate) async fn forget_model(settings: Option<&Arc<Settings>>, cancel: &CancellationToken) {
    remember(settings, cancel, |document| {
        if document.model.is_none() {
            return false;
        }
        document.model = None;
        true
    })
    .await;
}

/// Applies one change to the document under CAS. A failed remember is logged
/// and dropped: it follows a committed selection, which it must not undo.
async fn remember(
    settings: Option<&Arc<Settings>>,
    cancel: &CancellationToken,
    change: impl Fn(&mut Document) -> bool,
) {
    let Some(settings) = settings else {
        return;
    };
    for _ in 0..REMEMBER_ATTEMPTS {
        let stopped = cancel.clone();
        let snapshot = match settings
            .read_user(
                ReadUser {
                    source: SOURCE.into(),
                    scope: SettingsScope::User,
                },
                dim_agent_capabilities::host::cancelled_on(&stopped),
            )
            .await
        {
            Ok(snapshot) => snapshot,
            Err(SettingsFaceError::UnknownSource) => return,
            Err(error) => {
                tracing::warn!(%error, "session default was not remembered");
                return;
            }
        };
        let mut document: Document = match serde_json::from_value(snapshot.document) {
            Ok(document) => document,
            Err(error) => {
                tracing::warn!(%error, "session default was not remembered");
                return;
            }
        };
        if !change(&mut document) {
            return;
        }
        let Ok(value) = serde_json::to_value(&document) else {
            return;
        };
        let stopped = cancel.clone();
        match settings
            .replace_user(
                ReplaceUser {
                    source: SOURCE.into(),
                    scope: SettingsScope::User,
                    expected_revision: snapshot.revision.clone(),
                    document: value,
                },
                dim_agent_capabilities::host::cancelled_on(&stopped),
            )
            .await
        {
            Ok(_) => return,
            Err(SettingsFaceError::Conflict) => continue,
            Err(error) => {
                tracing::warn!(%error, "session default was not remembered");
                return;
            }
        }
    }
}

pub struct SessionDefaultsPlugin {
    settings: Key<Settings>,
}

impl SessionDefaultsPlugin {
    pub fn new(names: &Names<'_>) -> Result<Self> {
        Ok(Self {
            settings: names.key()?,
        })
    }
}

impl DynPlugin for SessionDefaultsPlugin {
    fn name(&self) -> &str {
        "SessionDefaults"
    }
    fn injects(&self) -> Vec<TypeKey> {
        vec![self.settings.erase()]
    }
    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect>> {
        Box::pin(async move {
            let settings = ctx.require_at(&self.settings)?;
            settings.register(ctx, source_declaration())?;
            Ok(Effect::Done)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_declaration_compiles_and_names_its_file() {
        let declaration = source_declaration();
        assert_eq!(declaration.source, SOURCE);
        assert_eq!(declaration.user_file, USER_FILE);
        crate::settings::SettingsEngine::check_declaration(&declaration)
            .expect("declaration compiles");
    }

    #[test]
    fn a_document_round_trips_as_the_client_writes_it() {
        let value = json!({
            "model": {"providerId": "deepseek", "modelId": "deepseek-chat"},
            "permissionPreset": "workspace-write"
        });
        let document: Document = serde_json::from_value(value.clone()).expect("document");
        let defaults = Defaults::from(document.clone());
        assert_eq!(
            defaults.model,
            Some(ModelId {
                provider_id: "deepseek".into(),
                model_id: "deepseek-chat".into(),
            })
        );
        assert_eq!(
            defaults.permission_preset,
            Some(PermissionPreset::WorkspaceWrite)
        );
        assert_eq!(serde_json::to_value(&document).expect("document"), value);
    }

    #[test]
    fn an_empty_document_keeps_every_process_default() {
        let document: Document = serde_json::from_value(json!({})).expect("document");
        assert_eq!(Defaults::from(document), Defaults::default());
    }
}
