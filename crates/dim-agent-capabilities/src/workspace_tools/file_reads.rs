//! Branch-level record of the text files this branch has read.
//!
//! A binding is what the model has seen of a file on this branch: its raw
//! byte revision and the text format `read` resolved (ADR agent-019).
//! Overwriting an existing file requires a binding from this branch whose
//! operation is still in the model's context (#524).

use crate::host::HostError;
use dim_agent_runtime::{
    Names, QueryComparison, QueryFilter, QueryOperand, QueryOutput, QueryPage, QueryPick,
    QuerySelect, QuerySpec, QueryValue, Timeline, TimelineQuery, TimelineQueryScope,
};
use dim_agent_types::TimelinePosition;
use rutis::Ctx;
use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, Key, TypeKey};
use std::{
    collections::HashMap,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    /// Only established by an explicit `read.encoding`; never guessed.
    Legacy {
        /// The requested name, lowercased, as echoed to the model.
        name: String,
        encoding: &'static encoding_rs::Encoding,
    },
}

impl serde::Serialize for TextEncoding {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.label())
    }
}

impl<'de> serde::Deserialize<'de> for TextEncoding {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let label = String::deserialize(deserializer)?;
        match label.as_str() {
            "utf8" => Ok(Self::Utf8),
            "utf16Le" => Ok(Self::Utf16Le),
            "utf16Be" => Ok(Self::Utf16Be),
            other => match other.strip_prefix("legacy:") {
                Some(name) => match encoding_rs::Encoding::for_label(name.as_bytes()) {
                    Some(encoding) => Ok(Self::Legacy {
                        name: name.to_owned(),
                        encoding,
                    }),
                    None => Err(serde::de::Error::custom(format!(
                        "unknown legacy encoding {name}"
                    ))),
                },
                None => Err(serde::de::Error::custom(format!(
                    "unknown text encoding {label}"
                ))),
            },
        }
    }
}

impl TextEncoding {
    /// The wire label a binding carries: the static encoding a legacy name
    /// resolves to stays with this owner.
    fn label(&self) -> String {
        match self {
            Self::Utf8 => "utf8".into(),
            Self::Utf16Le => "utf16Le".into(),
            Self::Utf16Be => "utf16Be".into(),
            Self::Legacy { name, .. } => format!("legacy:{name}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EncodingSource {
    Bom,
    User,
    Utf8Policy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Bom {
    None,
    Utf8,
    Utf16Le,
    Utf16Be,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Eol {
    None,
    Lf,
    Crlf,
    Mixed,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextFileBinding {
    /// SHA-256 of the raw file bytes.
    pub raw_revision: [u8; 32],
    pub encoding: TextEncoding,
    pub encoding_source: EncodingSource,
    pub bom: Bom,
    pub eol: Eol,
}

/// A binding and the sequence the branch had reached when the operation that
/// established it ran.
#[derive(Debug, Clone)]
struct Binding {
    text: TextFileBinding,
    established: u64,
}

/// What `write` may replace an existing file with.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WriteBinding {
    /// No operation on this branch bound the file.
    None,
    /// The operation that bound the file was compacted out of the context.
    Compacted,
    /// The binding of an operation still in the model's context.
    Text(TextFileBinding),
}

/// Bindings keyed by canonical path; lives as long as the branch instance.
pub struct FileReads {
    timeline: Arc<Timeline>,
    bindings: Mutex<HashMap<PathBuf, Binding>>,
}

impl FileReads {
    pub fn new(timeline: Arc<Timeline>) -> Self {
        Self {
            timeline,
            bindings: Mutex::new(HashMap::new()),
        }
    }
    /// The binding `edit` may use: it checks the model's `oldText` against the
    /// file itself, so a compaction does not take it away (#524).
    fn get(&self, path: &Path) -> Option<TextFileBinding> {
        self.bindings
            .lock()
            .unwrap()
            .get(path)
            .map(|binding| binding.text.clone())
    }
    /// The branch's last sequence: the operation starting now is cut out by
    /// every later compaction whose `retain_from` is a later event.
    fn established(&self) -> u64 {
        self.timeline.committed()
    }
    /// The binding `write` may use: only while the operation that established
    /// it is still in the model's context.
    async fn write_binding(&self, path: &Path) -> Result<WriteBinding, HostError> {
        let Some(binding) = self.bindings.lock().unwrap().get(path).cloned() else {
            return Ok(WriteBinding::None);
        };
        Ok(if self.in_context(binding.established).await? {
            WriteBinding::Text(binding.text)
        } else {
            WriteBinding::Compacted
        })
    }
    fn set(&self, path: PathBuf, text: TextFileBinding, established: u64) {
        self.bindings
            .lock()
            .unwrap()
            .insert(path, Binding { text, established });
    }
    /// Whether no completed `context/compaction` on this branch cut at or after
    /// the operation that ran when the branch reached `established`.
    ///
    /// `established` is the branch's last sequence when the operation started,
    /// after its tool call committed, and no legal cut separates a tool call
    /// from its result. So a `retain_from` in this range lies after the
    /// operation's result, and one before it keeps the result (#524). The
    /// compactions this check folds are published before it runs: the model
    /// call that led to the write tool was written after them, and a batch is
    /// published only after every batch committed before it.
    async fn in_context(&self, established: u64) -> Result<bool, HostError> {
        let now = self.timeline.sequence();
        if now <= established {
            return Ok(true);
        }
        let completed = self
            .timeline
            .query(TimelineQuery {
                scope: TimelineQueryScope::Branch,
                from: Some(TimelinePosition {
                    branch_id: self.timeline.branch_id(),
                    sequence: established + 1,
                }),
                through: Some(now),
                include_publishing: false,
                query: QuerySpec {
                    filter: Some(QueryFilter::And {
                        conditions: vec![
                            QueryFilter::In {
                                value: QueryOperand::Field {
                                    path: "kind".into(),
                                },
                                values: vec!["context/compaction".into()],
                            },
                            QueryFilter::In {
                                value: QueryOperand::Field {
                                    path: "data.status".into(),
                                },
                                values: vec!["completed".into()],
                            },
                        ],
                    }),
                    select: QuerySelect::Fields {
                        fields: vec!["data.retain_from".into()],
                    },
                    group_by: vec![],
                    pick: Some(QueryPick::Last),
                    order_by: vec![],
                },
                page: Some(QueryPage {
                    limit: NonZeroU64::MIN,
                    after: None,
                }),
            })
            .await
            .map_err(|error| {
                HostError::failed(format!("Failed to read the branch timeline: {error}"))
            })?;
        let QueryOutput::Rows { rows } = completed.result else {
            unreachable!("field selection returns rows")
        };
        let Some(row) = rows.into_iter().next() else {
            return Ok(true);
        };
        let [QueryValue::Value { value: retain_from }] = row.values.as_slice() else {
            unreachable!("completed compaction has a retain_from")
        };
        let cut = self
            .timeline
            .query(TimelineQuery {
                scope: TimelineQueryScope::Branch,
                from: None,
                through: Some(now),
                include_publishing: false,
                query: QuerySpec {
                    filter: Some(QueryFilter::And {
                        conditions: vec![
                            QueryFilter::In {
                                value: QueryOperand::Field { path: "id".into() },
                                values: vec![retain_from.clone()],
                            },
                            QueryFilter::Compare {
                                left: QueryOperand::Field {
                                    path: "position.sequence".into(),
                                },
                                comparison: QueryComparison::Gt,
                                right: QueryOperand::Value {
                                    value: established.into(),
                                },
                            },
                        ],
                    }),
                    select: QuerySelect::Exists,
                    group_by: vec![],
                    pick: None,
                    order_by: vec![],
                },
                page: None,
            })
            .await
            .map_err(|error| {
                HostError::failed(format!("Failed to read the branch timeline: {error}"))
            })?;
        let QueryOutput::Exists { exists } = cut.result else {
            unreachable!("existence selection returns a boolean")
        };
        Ok(!exists)
    }
}

/// The read state of one line, reached by id: the binding the file tools hold
/// and the four operations they call on it, at the async boundary they run in.
#[derive(Clone)]
pub struct Reads<'a>(Source<'a>);

#[derive(Clone)]
enum Source<'a> {
    /// The line's own owner, reached by id.
    Routed {
        scope: &'a dim_agent_runtime::SessionScope,
        line: String,
    },
    /// The owner itself, for the unit tests that run a tool without a Session.
    #[allow(dead_code, reason = "unit tests construct it directly")]
    Local(&'a FileReads),
}

/// One line's bound text read state.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadBindingRequest {
    pub path: String,
    #[serde(default)]
    pub binding: Option<TextFileBinding>,
    #[serde(default)]
    pub established: u64,
}

impl<'a> Reads<'a> {
    pub(crate) fn new(scope: &'a dim_agent_runtime::SessionScope, line: &str) -> Self {
        Self(Source::Routed {
            scope,
            line: line.to_owned(),
        })
    }
    /// The owner's own state, for a test that runs a tool without a Session.
    pub fn local(reads: &'a FileReads) -> Self {
        Self(Source::Local(reads))
    }
    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        args: Vec<serde_json::Value>,
    ) -> Result<T, HostError> {
        let Source::Routed { scope, line } = &self.0 else {
            return Err(HostError::failed("a local read owner is called directly"));
        };
        let reply = scope
            .line_call(dim_agent_runtime::LineCall::new(
                line.clone(),
                "fileReads",
                method,
                args,
            ))
            .await
            .map_err(|error| HostError::failed(error.to_string()))?;
        serde_json::from_value(reply.unwrap_or_default())
            .map_err(|error| HostError::failed(error.to_string()))
    }
    /// The line's last committed sequence when the operation started.
    pub(crate) async fn established(&self) -> Result<u64, HostError> {
        let Source::Local(reads) = &self.0 else {
            return self.call("establishedAt", vec![]).await;
        };
        Ok(reads.established())
    }
    /// The binding `edit` may use, checked against the file itself.
    pub(crate) async fn get(&self, path: &Path) -> Result<Option<TextFileBinding>, HostError> {
        let Source::Local(reads) = &self.0 else {
            return self.call("binding", vec![path_arg(path)?]).await;
        };
        Ok(reads.get(path))
    }
    /// Records the binding `read` established.
    pub(crate) async fn set(
        &self,
        path: PathBuf,
        binding: TextFileBinding,
        established: u64,
    ) -> Result<(), HostError> {
        if let Source::Local(reads) = &self.0 {
            reads.set(path, binding, established);
            return Ok(());
        }
        let request = ReadBindingRequest {
            path: path
                .to_str()
                .ok_or_else(|| HostError::failed(format!("not a UTF-8 path: {}", path.display())))?
                .to_owned(),
            binding: Some(binding),
            established,
        };
        self.call::<()>(
            "setBinding",
            vec![serde_json::to_value(request)
                .map_err(|error| HostError::failed(error.to_string()))?],
        )
        .await
    }
    /// The binding `write` may use, only while its establishing operation is in
    /// the model's context.
    pub(crate) async fn write_binding(&self, path: &Path) -> Result<WriteBinding, HostError> {
        let Source::Local(reads) = &self.0 else {
            return self.call("writeBinding", vec![path_arg(path)?]).await;
        };
        reads.write_binding(path).await
    }
}

fn path_arg(path: &Path) -> Result<serde_json::Value, HostError> {
    let text = path
        .to_str()
        .ok_or_else(|| HostError::failed(format!("not a UTF-8 path: {}", path.display())))?;
    Ok(serde_json::json!(text))
}

#[rutis::service]
impl FileReads {
    /// The line's last committed sequence: the operation starting now is cut
    /// out by every later compaction whose `retain_from` is a later event.
    pub fn established_at(&self) -> u64 {
        self.established()
    }
    /// The binding `edit` may use for `path`.
    pub fn binding(&self, path: String) -> Option<TextFileBinding> {
        self.get(Path::new(&path))
    }
    /// Records `request.binding` for `request.path`.
    pub fn set_binding(&self, request: ReadBindingRequest) -> std::result::Result<(), ReadError> {
        let Some(binding) = request.binding else {
            return Ok(());
        };
        self.set(PathBuf::from(request.path), binding, request.established);
        Ok(())
    }
    /// The binding `write` may use for `path`.
    pub async fn write_binding_at(&self, path: String) -> std::result::Result<WriteBinding, ReadError> {
        self.write_binding(Path::new(&path))
            .await
            .map_err(|error| ReadError {
                message: error.to_string(),
            })
    }
}

/// Why a line's read state could not answer.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, thiserror::Error)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[error("{message}")]
pub struct ReadError {
    pub message: String,
}

pub struct FileReadsPlugin {
    reads: Key<FileReads>,
    timeline: Key<Timeline>,
}
impl FileReadsPlugin {
    pub fn new(names: &Names<'_>) -> rutis::Result<Self> {
        Ok(Self {
            reads: names.key()?,
            timeline: names.key()?,
        })
    }
}
impl DynPlugin for FileReadsPlugin {
    fn name(&self) -> &str {
        "FileReads"
    }
    fn injects(&self) -> Vec<TypeKey> {
        vec![self.timeline.erase()]
    }
    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, rutis::Result<Effect>> {
        Box::pin(async move {
            let timeline = ctx.require_at(&self.timeline)?;
            ctx.provide_at(self.reads.clone(), Arc::new(FileReads::new(timeline)))?;
            Ok(Effect::Done)
        })
    }
}
