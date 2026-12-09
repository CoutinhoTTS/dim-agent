//! The `providerService` face over the Fun-owned catalog.
//!
//! Upstream routes model reads (`resolve`, `preferences`, `selectable`) and
//! one-shot invocations through [`ProviderOperations`], not through the
//! selection and selectable hosts this crate used to provide. This face
//! answers them from the same `FunConnection` the connection resolvers use,
//! so a `--fun-providers` daemon serves the same calls a product or
//! `--model-config` daemon does.

use crate::plugin::FunConnection;
use dim_agent_capabilities::auxiliary_model::{self, Collected};
use dim_agent_capabilities::host::{
    HostError, HostErrorKind, HostFuture, ModelFailurePolicy, ModelHost, ModelPortError,
    ResolveModelConnection, reasoning_config,
};
use dim_agent_capabilities::model_provider::{RecoveryContext, invoke_with_recovery};
use dim_agent_capabilities::provider_service::{
    AdoptStartupFn, AdoptStartupReply, AdoptStartupRequest, CredentialReply, CredentialRequest,
    InvokeMode, InvokeReply, InvokeRequest, MediaRouteReply, MediaRouteRequest, PreferencesRequest,
    ProviderOperations, ResolveRequest, RetainStartupRequest, SelectableReply, SelectableRequest,
};
use dim_agent_types::{ModelId, ModelSelection};
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

pub(crate) struct FunFace {
    pub(crate) connection: Arc<FunConnection>,
    pub(crate) host: Arc<ModelHost>,
}

struct OncePolicy;

impl ModelFailurePolicy for OncePolicy {
    fn forbids_retry(&self, _error: &HostError) -> bool {
        true
    }
}

fn unavailable() -> HostError {
    HostError::classified(HostErrorKind::Unsupported, "Model is unavailable")
}

/// Applies a reasoning effort to a resolved selection from the catalog's own
/// declaration: the model names the protocol and the snapshot carries the
/// effort options, so the pick is validated the way `model_selection` does.
fn apply_effort(
    connection: &FunConnection,
    selection: &mut ModelSelection,
    effort: &str,
) -> Result<(), HostError> {
    let catalog = connection.catalog()?;
    let model = catalog.get(&selection.provider_id, &selection.model_id)?;
    let snapshot = selection.capability_snapshot.as_ref().ok_or_else(|| {
        HostError::classified(
            HostErrorKind::InvalidRequest,
            "Reasoning requires a capability declaration",
        )
    })?;
    let base = selection.config.clone().unwrap_or_default();
    selection.config = Some(
        reasoning_config(&base, snapshot, model.protocol, effort)
            .map_err(|error| HostError::classified(HostErrorKind::InvalidRequest, error))?,
    );
    Ok(())
}

impl ProviderOperations for FunFace {
    fn resolve(
        &self,
        request: ResolveRequest,
        cancel: CancellationToken,
    ) -> HostFuture<'_, ModelSelection> {
        let connection = self.connection.clone();
        Box::pin(async move {
            let mut selection = connection
                .resolve_selection(
                    request.explicit,
                    request.cwd.map(std::path::PathBuf::from),
                    cancel,
                )
                .await?;
            if let Some(effort) = request.reasoning_effort {
                apply_effort(&connection, &mut selection, &effort)?;
            }
            Ok(selection)
        })
    }

    fn preferences(
        &self,
        request: PreferencesRequest,
        cancel: CancellationToken,
    ) -> HostFuture<'_, ModelSelection> {
        let connection = self.connection.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(HostError::Cancelled("Model selection cancelled".into()));
            }
            let catalog = connection.catalog()?;
            let id = ModelId {
                provider_id: request.current.provider_id.clone(),
                model_id: request.current.model_id.clone(),
            };
            let snapshot = catalog
                .snapshot(&id.provider_id, &id.model_id)
                .ok_or_else(|| {
                    HostError::failed(format!(
                        "Model is not configured: {}/{}",
                        id.provider_id, id.model_id
                    ))
                })?;
            let model = catalog.get(&id.provider_id, &id.model_id)?;
            let mut selection = ModelSelection {
                provider_id: id.provider_id,
                model_id: id.model_id,
                capability_snapshot: Some(snapshot),
                config: Some(model.defaults.clone()),
                metadata: Some(dim_agent_types::RequestMetadata {
                    extensions: serde_json::Map::from_iter([(
                        "providerProtocol".into(),
                        serde_json::json!(model.protocol),
                    )]),
                    ..Default::default()
                }),
            };
            let values = request.update.values();
            if values == Default::default() {
                return Ok(selection);
            }
            apply_effort(
                &connection,
                &mut selection,
                values
                    .reasoning_effort
                    .as_deref()
                    .unwrap_or("provider-default"),
            )?;
            Ok(selection)
        })
    }

    fn selectable(
        &self,
        _request: SelectableRequest,
        cancel: CancellationToken,
    ) -> HostFuture<'_, SelectableReply> {
        let connection = self.connection.clone();
        Box::pin(async move {
            let models = connection.selectable(cancel).await?;
            let catalog = connection.catalog()?;
            Ok(SelectableReply {
                models,
                default: Some(catalog.default_model().clone()),
                modality: Vec::new(),
            })
        })
    }

    fn invoke(
        &self,
        request: InvokeRequest,
        cancel: CancellationToken,
    ) -> HostFuture<'_, InvokeReply> {
        let connection = self.connection.clone();
        let host = self.host.clone();
        Box::pin(async move {
            if connection.generation.is_cancelled() {
                return Err(HostError::classified(
                    HostErrorKind::OwnerClosed,
                    "Provider catalog owner is closed",
                ));
            }
            let InvokeRequest { mut request, mode } = request;
            let model = ModelId {
                provider_id: request.provider_id.clone(),
                model_id: request.model_id.clone(),
            };
            let catalog = connection.catalog()?;
            let entry = catalog
                .get(&model.provider_id, &model.model_id)
                .map_err(|_| unavailable())?;
            let config = request.config.get_or_insert_with(|| entry.defaults.clone());
            config.max_tokens = Some(
                config
                    .max_tokens
                    .map_or(entry.output_allowance as f64, |max| {
                        max.min(entry.output_allowance as f64)
                    }),
            );
            if request.messages.is_empty() {
                return Err(HostError::classified(
                    HostErrorKind::InvalidRequest,
                    "messages must not be empty",
                ));
            }
            if request
                .config
                .as_ref()
                .and_then(|config| config.max_tokens)
                .is_some_and(|max| max <= 0.0)
            {
                return Err(HostError::classified(
                    HostErrorKind::InvalidRequest,
                    "maxOutputTokens must be positive",
                ));
            }
            let request = Arc::new(request);
            let images = auxiliary_model::explicit_images(&request)?;
            let mut resolved = ResolveModelConnection::resolve(
                connection.as_ref(),
                request.clone(),
                cancel.clone(),
            )
            .await?;
            let destination = resolved.connection.image_destination();
            for source in images {
                auxiliary_model::require_sendable_image(
                    destination.protocol,
                    destination.preset,
                    &source.media_type,
                )?;
            }
            if mode == InvokeMode::Once {
                resolved.failure_policy = Some(Arc::new(OncePolicy));
            }
            let started = Instant::now();
            let result = invoke_with_recovery(
                &host,
                &request,
                RecoveryContext::Standalone,
                resolved,
                &cancel,
                &mut (),
                |stream, _, _, _| Box::pin(auxiliary_model::collect(stream)),
            )
            .await;
            auxiliary_model::record(&model, started, result.as_ref());
            result.map(
                |Collected {
                     text,
                     stop_reason,
                     usage,
                 }| InvokeReply {
                    text,
                    stop_reason,
                    usage,
                },
            )
        })
    }

    fn media_route(
        &self,
        _request: MediaRouteRequest,
        _cancel: CancellationToken,
    ) -> HostFuture<'_, MediaRouteReply> {
        Box::pin(async { Err(unavailable()) })
    }

    fn credential(
        &self,
        _request: CredentialRequest,
        _cancel: CancellationToken,
    ) -> HostFuture<'_, CredentialReply> {
        Box::pin(async { Err(unavailable()) })
    }

    fn adopt_startup(
        &self,
        _request: AdoptStartupRequest,
        _adopt: AdoptStartupFn,
        _cancel: CancellationToken,
    ) -> rutis::host::BoxFuture<'_, Result<AdoptStartupReply, ModelPortError>> {
        Box::pin(async {
            Err(ModelPortError::ModelUnavailable {
                message: "The Fun catalog has no startup admission".into(),
            })
        })
    }

    fn retain_startup(
        &self,
        _request: RetainStartupRequest,
        _cancel: CancellationToken,
    ) -> HostFuture<'_, ()> {
        Box::pin(async { Err(unavailable()) })
    }
}
