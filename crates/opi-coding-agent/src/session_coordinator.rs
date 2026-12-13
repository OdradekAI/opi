//! Session lifecycle coordinator bridging harness, session writer,
//! compaction engine, and usage accumulation.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use opi_agent::compaction::{CompactionConfig, CompactionEngine, DefaultCompactionHooks, Entry};
use opi_agent::evidence::RuntimeInputBinding;
use opi_agent::message::{AgentMessage, CompactionSummaryMessage};
use opi_agent::session::{
    CompactionEntry, ExtensionStateEntry, LabelAction, LabelEntry, LeafEntry, MessageEntry,
    ModelChangeEntry, ModelInputSource, SessionEntry, SessionHeader, SessionInfoEntry,
    SessionWriter, ThinkingLevelChangeEntry,
};
use opi_agent::session_event::{CompactionReason, CompactionResult, ThinkingLevel};
use opi_ai::ModelPricing;
use opi_ai::message::{AssistantContent, Message, ToolResultMessage};
use opi_ai::stream::{CumulativeUsage, Usage};

use crate::pricing::lookup_pricing;

static ENTRY_SEQ: AtomicU64 = AtomicU64::new(1);
static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

/// A read-only preparation. IDs are reserved here, but no session bytes or
/// coordinator state change until the validated candidate is committed.
pub(crate) struct PreparedCompaction {
    pub compacted: Vec<AgentMessage>,
    pub kept: Vec<AgentMessage>,
    pub tail: Vec<AgentMessage>,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    prepared: Vec<(SessionEntry, Entry)>,
    kept_entries: Vec<Entry>,
    kept_indices: Vec<usize>,
    expected_tip: Option<String>,
    usage: Usage,
    user_count: u32,
}

impl PreparedCompaction {
    pub fn persisted_messages(&self) -> Vec<AgentMessage> {
        self.prepared
            .iter()
            .map(|(_, entry)| entry.message.clone())
            .collect()
    }
    pub fn candidate_context(&self, summary: &str) -> Vec<AgentMessage> {
        let tokens_after = crate::compaction::estimate_messages(&self.kept)
            .saturating_add(opi_ai::context::estimate_text_tokens(summary));
        let mut context = vec![AgentMessage::CompactionSummary(CompactionSummaryMessage {
            summary: summary.to_owned(),
            first_kept_entry_id: self.first_kept_entry_id.clone(),
            tokens_before: self.tokens_before,
            tokens_after,
        })];
        context.extend(self.kept.clone());
        context.extend(self.tail.clone());
        context
    }
}

/// Result of a compaction triggered during `on_turn_end`.
///
/// The harness uses these fields to (a) install `[summary, ...kept]` as the
/// new Agent message buffer, (b) emit `CompactionStart`/`End` events, and
/// (c) propagate token-before/after on the session event protocol.
pub struct CompactionResultOutput {
    pub summary: CompactionSummaryMessage,
    /// New Agent message buffer to install: `[summary, ...kept_messages]`.
    pub new_agent_messages: Vec<AgentMessage>,
    pub reason: CompactionReason,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub first_kept_entry_id: String,
    pub diagnostic: opi_agent::Diagnostic,
}

#[derive(Debug, thiserror::Error)]
#[error("session batch append failed and rollback cleanup failed")]
pub(crate) struct SessionBatchRollbackError {
    #[source]
    append_error: std::io::Error,
    rollback_error: std::io::Error,
}

#[cfg(test)]
impl SessionBatchRollbackError {
    fn append_error(&self) -> &std::io::Error {
        &self.append_error
    }

    fn rollback_error(&self) -> &std::io::Error {
        &self.rollback_error
    }
}

pub struct SessionCoordinator {
    writer: SessionWriter,
    compaction: CompactionEngine,
    usage: CumulativeUsage,
    session_id: String,
    session_path: PathBuf,
    runtime_input_binding: RuntimeInputBinding,
    model: String,
    model_pricing: Option<ModelPricing>,
    /// Entries accumulated so far, used as compaction input.
    /// Indexed in parallel with `agent_message_indices`.
    entries: Vec<Entry>,
    /// For each `entries[i]`, the index into the Agent's internal message
    /// buffer when that entry was appended. Used to compute which Agent
    /// messages survive a compaction.
    agent_message_indices: Vec<usize>,
    /// Running count of how many messages the Agent has accumulated.
    /// Updated on every `on_turn_end` call.
    agent_message_count: usize,
    /// Cumulative token count at the last compaction. The threshold check
    /// uses `current_total - watermark` so compaction doesn't re-trigger
    /// every turn after the threshold is crossed once.
    compaction_watermark_tokens: u64,
    /// Last persisted Message/Compaction entry on the active branch.
    active_tip_entry_id: Option<String>,
    /// Latest `session_info` name on the active branch. UI-visible
    /// metadata; never enters provider context. Seeded by `open_existing` and
    /// updated by `append_session_info`.
    name: Option<String>,
    /// Active label set on the active branch: `Add`/`Remove`
    /// applied in append order, deduplicated, preserving first-`Add` order.
    /// UI-visible metadata; never enters provider context. Seeded by
    /// `open_existing` and updated by `append_label`.
    labels: Vec<String>,
    /// A failed rollback leaves the durable tail indeterminate. Reject every
    /// later write until the session is reopened and reconstructed from disk.
    writer_poisoned: bool,
    #[cfg(test)]
    append_failure_after: Option<usize>,
    #[cfg(test)]
    post_write_sync_failure_after: Option<usize>,
    #[cfg(test)]
    rollback_failure: bool,
}

impl SessionCoordinator {
    pub fn new(
        dir: &Path,
        cwd: &str,
        compaction_config: CompactionConfig,
        model: impl Into<String>,
        runtime_input_binding: RuntimeInputBinding,
    ) -> std::io::Result<Self> {
        Self::new_with_context_prefix(dir, cwd, compaction_config, model, runtime_input_binding, 0)
    }

    /// Start after the Agent's in-memory bootstrap messages. Subsequent
    /// entries use indices into the complete Agent context. The session
    /// starts at its header, with the bootstrap prefix supplied by the host.
    pub(crate) fn new_with_context_prefix(
        dir: &Path,
        cwd: &str,
        compaction_config: CompactionConfig,
        model: impl Into<String>,
        runtime_input_binding: RuntimeInputBinding,
        context_prefix_len: usize,
    ) -> std::io::Result<Self> {
        let id = generate_session_id();
        let timestamp = now_iso();
        let model = model.into();
        let header = SessionHeader::new(
            id.clone(),
            timestamp,
            cwd.into(),
            None,
            runtime_input_binding.clone(),
        );
        let path = dir.join(format!("{id}.jsonl"));
        std::fs::create_dir_all(dir)?;
        let writer = SessionWriter::create(&path, header)?;
        Ok(Self {
            writer,
            compaction: CompactionEngine::new(compaction_config),
            usage: CumulativeUsage::default(),
            session_id: id,
            session_path: path,
            runtime_input_binding,
            model,
            model_pricing: None,
            entries: Vec::new(),
            agent_message_indices: Vec::new(),
            agent_message_count: context_prefix_len,
            compaction_watermark_tokens: 0,
            active_tip_entry_id: None,
            name: None,
            labels: Vec::new(),
            writer_poisoned: false,
            #[cfg(test)]
            append_failure_after: None,
            #[cfg(test)]
            post_write_sync_failure_after: None,
            #[cfg(test)]
            rollback_failure: false,
        })
    }

    /// Construct a coordinator with a deterministic fixture binding.
    ///
    /// Production session creation must use [`Self::new`] with the exact
    /// trusted-product binding for the run.
    #[doc(hidden)]
    pub fn new_for_test(
        dir: &Path,
        cwd: &str,
        compaction_config: CompactionConfig,
        model: impl Into<String>,
    ) -> std::io::Result<Self> {
        let model = model.into();
        let digest = opi_agent::evidence::ContentDigest::from_hex(
            crate::tool_authority::digest_of(&format!("test-session\ncwd:{cwd}\nmodel:{model}")),
        )
        .expect("digest_of returns a canonical SHA-256 hex digest");
        let source = opi_agent::evidence::AssemblyIdentity::new("opi.session.fixture")
            .expect("static fixture assembly identity is valid");
        Self::new(
            dir,
            cwd,
            compaction_config,
            model,
            RuntimeInputBinding::direct(digest, source),
        )
    }

    /// Open an existing session file for appending (resume).
    ///
    /// `existing_entries` are the prior session entries already loaded by the
    /// caller via `SessionReader::read_all`. Only entries on the active branch
    /// (determined by the last `Leaf` pointer) are replayed into the internal
    /// compaction buffer — matching the ordering used by `reconstruct_context`
    /// for the Agent's message buffer. Legacy sessions without Leaf entries
    /// fall back to file-order replay.
    ///
    /// Compaction entries are honored by replaying their semantics: the
    /// kept tail (entries from `first_kept_entry_id` onward, persisted before
    /// the marker) is preserved, the summary occupies a synthetic slot at
    /// index 0 of the post-compaction agent buffer, and indices are rebuilt
    /// to match the runtime layout `[summary, ...kept_tail, ...post_marker]`.
    /// If `first_kept_entry_id` cannot be located among the already-replayed
    /// entries (corrupt or forward-incompatible session), the buffer is
    /// reset entirely — matching the legacy defensive behavior.
    pub fn open_existing(
        path: PathBuf,
        session_id: String,
        existing_entries: &[SessionEntry],
        prior_agent_message_count: usize,
        compaction_config: CompactionConfig,
        model: impl Into<String>,
    ) -> std::io::Result<Self> {
        let validated = opi_agent::session::SessionReader::read_validated_with_recovery(&path)?;
        if validated.header.id != session_id {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "session header id does not match the requested session",
            ));
        }
        let runtime_input_binding = validated.runtime_input_binding;
        let writer = SessionWriter::open(&path)?;

        // Advance the global sequence counter past any existing IDs.
        advance_seq_from_entries(existing_entries);

        // Replay entries through the opi-agent active-chain selector so the
        // coordinator's compaction buffer stays aligned with the Agent's
        // reconstructed message buffer, including degraded Leaf fallback.
        let ordered = crate::session_cli::select_ordered_entries(existing_entries);
        let active_tip_entry_id = ordered
            .iter()
            .rev()
            .find_map(|entry| content_entry_id(entry).map(ToOwned::to_owned));

        let mut entries: Vec<Entry> = Vec::new();
        let mut indices: Vec<usize> = Vec::new();
        let mut agent_idx: usize = 0;
        let mut total_input: u64 = 0;
        let mut total_output: u64 = 0;
        let mut total_cache_read: u64 = 0;
        let mut total_cache_write: u64 = 0;
        let mut total_cache_write_1h: Option<u64> = None;
        let mut total_reasoning: Option<u64> = None;
        let mut unknown_turns: u32 = 0;
        // Count turns as user messages — each user prompt drives exactly one
        // on_turn_end call. Counting assistant messages would overcount because
        // a single user turn can produce multiple assistant messages (tool call
        // + final response).
        let mut user_count: u32 = 0;
        let mut saw_user_turn = false;
        let mut turn_has_unknown_usage = false;

        for entry in ordered {
            match entry {
                SessionEntry::Message(m) => {
                    // Accumulate usage from persisted assistant messages and
                    // count turns by user messages.
                    match &m.message {
                        Message::Assistant(a) => {
                            total_input += a.usage.input_tokens as u64;
                            total_output += a.usage.output_tokens as u64;
                            total_cache_read += a.usage.cache_read_tokens as u64;
                            total_cache_write += a.usage.cache_write_tokens as u64;
                            if let Some(tokens) = a.usage.cache_write_1h_tokens {
                                total_cache_write_1h =
                                    Some(total_cache_write_1h.unwrap_or(0).saturating_add(tokens));
                            }
                            if let Some(tokens) = a.usage.reasoning_tokens {
                                total_reasoning =
                                    Some(total_reasoning.unwrap_or(0).saturating_add(tokens));
                            }
                            let usage_is_known =
                                a.usage.is_reported() || a.usage.bucket_total_tokens() > 0;
                            if !usage_is_known {
                                if saw_user_turn {
                                    turn_has_unknown_usage = true;
                                } else {
                                    unknown_turns += 1;
                                }
                            }
                        }
                        Message::User(_) => {
                            if saw_user_turn && turn_has_unknown_usage {
                                unknown_turns += 1;
                            }
                            user_count += 1;
                            saw_user_turn = true;
                            turn_has_unknown_usage = false;
                        }
                        _ => {}
                    }
                    entries.push(Entry {
                        id: m.id.clone(),
                        message: AgentMessage::Llm(m.message.clone()),
                    });
                    indices.push(agent_idx);
                    agent_idx += 1;
                }
                SessionEntry::Compaction(c) => {
                    if let Some(summary) = &c.summary_usage {
                        let usage = &summary.usage;
                        total_input += u64::from(usage.input_tokens);
                        total_output += u64::from(usage.output_tokens);
                        total_cache_read += u64::from(usage.cache_read_tokens);
                        total_cache_write += u64::from(usage.cache_write_tokens);
                        if let Some(tokens) = usage.cache_write_1h_tokens {
                            total_cache_write_1h =
                                Some(total_cache_write_1h.unwrap_or(0).saturating_add(tokens));
                        }
                        if let Some(tokens) = usage.reasoning_tokens {
                            total_reasoning =
                                Some(total_reasoning.unwrap_or(0).saturating_add(tokens));
                        }
                        if !usage.is_reported() {
                            unknown_turns += 1;
                        }
                    } else {
                        unknown_turns += 1;
                    }
                    let kept_start = entries.iter().position(|e| e.id == c.first_kept_entry_id);
                    let mut kept: Vec<Entry> = match kept_start {
                        Some(idx) => entries.split_off(idx),
                        None => Vec::new(),
                    };
                    for entry in &mut kept {
                        crate::compaction::invalidate_usage(std::slice::from_mut(
                            &mut entry.message,
                        ));
                    }
                    let kept_count = kept.len();
                    // Rebuild entries with the compaction summary at index 0,
                    // followed by the kept tail. This mirrors the runtime
                    // compaction layout so a subsequent compaction sees the
                    // full context including prior summaries.
                    let summary_entry = Entry {
                        id: format!("sum-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed)),
                        message: AgentMessage::CompactionSummary(CompactionSummaryMessage {
                            summary: c.summary.clone(),
                            first_kept_entry_id: c.first_kept_entry_id.clone(),
                            tokens_before: c.tokens_before,
                            tokens_after: c.tokens_after,
                        }),
                    };
                    let mut rebuilt = Vec::with_capacity(1 + kept_count);
                    rebuilt.push(summary_entry);
                    rebuilt.extend(kept);
                    entries = rebuilt;
                    indices = (0..=kept_count).collect();
                    agent_idx = 1 + kept_count;
                }
                SessionEntry::Leaf(_) => {}
                _ => {}
            }
        }

        if saw_user_turn && turn_has_unknown_usage {
            unknown_turns += 1;
        }

        let usage = CumulativeUsage::from_totals(
            total_input,
            total_output,
            total_cache_read,
            total_cache_write,
            total_cache_write_1h,
            total_reasoning,
            user_count,
            unknown_turns,
        );
        let watermark = usage.as_usage().bucket_total_tokens();

        // Seed the live name/labels view from the persisted
        // active-chain metadata so `/session info` and RPC `session_info`
        // reflect prior writes without a full reconstruct pass. `ordered`
        // is used for the compaction buffer, so we scan the raw entries
        // directly, filtering to the full active entry chain (or accepting
        // rootless metadata when no content exists yet). Mirrors the
        // `reconstruct_context` derivation and the
        // `latest_extension_state_entry_for_active_branch` filter pattern.
        let (name, labels) = seed_metadata_from_entries(existing_entries);

        Ok(Self {
            writer,
            compaction: CompactionEngine::new(compaction_config),
            usage,
            session_id,
            session_path: path,
            runtime_input_binding,
            model: model.into(),
            model_pricing: None,
            entries,
            agent_message_indices: indices,
            agent_message_count: prior_agent_message_count,
            compaction_watermark_tokens: watermark,
            active_tip_entry_id,
            name,
            labels,
            writer_poisoned: false,
            #[cfg(test)]
            append_failure_after: None,
            #[cfg(test)]
            post_write_sync_failure_after: None,
            #[cfg(test)]
            rollback_failure: false,
        })
    }

    /// Persist only the new messages from a completed turn.
    ///
    /// `new_messages` should contain only the messages produced during this
    /// turn (not the full conversation history). The caller is responsible for
    /// slicing appropriately. `turn_start_agent_index` is the index in the
    /// Agent's full message buffer where `new_messages[0]` lives.
    ///
    /// Returns `Ok(Some(CompactionReason))` if compaction should be triggered
    /// (the caller should emit `CompactionStart`, then call
    /// `execute_compaction`). Returns `Ok(None)` if no compaction is needed.
    /// Returns `Err` if a session write failed.
    pub fn on_turn_end(
        &mut self,
        new_messages: &[AgentMessage],
        usage: &Usage,
        turn_start_agent_index: usize,
    ) -> Result<Option<CompactionReason>, std::io::Error> {
        self.ensure_session_path_available()?;
        let checkpoint = self.writer.checkpoint()?;

        let mut agent_idx = turn_start_agent_index;
        let mut parent_id = self.active_tip_entry_id.clone();
        let mut prepared = Vec::new();
        for msg in new_messages {
            if let AgentMessage::Llm(m) = msg {
                let persisted_message = message_for_session(m);
                let entry_id = format!("msg-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed));
                let entry = SessionEntry::Message(MessageEntry {
                    id: entry_id.clone(),
                    parent_id: parent_id.clone(),
                    timestamp: now_iso(),
                    message: persisted_message,
                });
                parent_id = Some(entry_id.clone());
                prepared.push((
                    entry,
                    Entry {
                        id: entry_id,
                        message: msg.clone(),
                    },
                    agent_idx,
                ));
            }
            agent_idx += 1;
        }
        let last_persisted_entry_id = prepared.last().map(|(_, entry, _)| entry.id.clone());
        let leaf = last_persisted_entry_id.as_ref().map(|tip| {
            SessionEntry::Leaf(LeafEntry {
                id: format!("leaf-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed)),
                parent_id: Some(tip.clone()),
                timestamp: now_iso(),
                entry_id: tip.clone(),
            })
        });
        let append_result = self.append_entries(
            prepared
                .iter()
                .map(|(entry, _, _)| entry)
                .chain(leaf.iter()),
        );
        if let Err(append_error) = append_result {
            return Err(self.rollback_or_poison(checkpoint, append_error));
        }

        self.usage.accumulate(usage);
        for (_, entry, index) in prepared {
            self.entries.push(entry);
            self.agent_message_indices.push(index);
        }
        self.agent_message_count = agent_idx;
        if let Some(tip) = last_persisted_entry_id {
            self.active_tip_entry_id = Some(tip);
        }

        // Check threshold-based compaction after each turn.
        // Use tokens accumulated since the last compaction (watermark) so
        // compaction doesn't re-trigger every turn after the first crossing.
        let total_tokens = self.usage.as_usage().bucket_total_tokens();
        let delta = total_tokens.saturating_sub(self.compaction_watermark_tokens);
        if self
            .compaction
            .should_compact(delta, CompactionReason::Threshold)
        {
            Ok(Some(CompactionReason::Threshold))
        } else {
            Ok(None)
        }
    }

    /// Execute compaction after `on_turn_end` returned `Some(reason)`.
    /// The caller should emit `CompactionStart` before calling this and
    /// `CompactionEnd` afterwards.
    ///
    /// Returns `Err` if the compaction marker and its Leaf could not both be
    /// persisted. In that case the in-memory state is left unchanged (no
    /// buffer replacement, no watermark advance) and the durable pair is
    /// rolled back so the session file stays consistent with the runtime.
    pub fn execute_compaction(
        &mut self,
        reason: CompactionReason,
    ) -> Result<Option<CompactionResultOutput>, std::io::Error> {
        self.run_compaction(reason)
    }

    /// Backwards-compatible variant used by tests that don't track Agent indices.
    /// Assumes `new_messages` are appended starting at the current message count.
    /// Runs compaction inline if needed (no separate event emission).
    pub fn on_turn_end_simple(
        &mut self,
        new_messages: &[AgentMessage],
        usage: &Usage,
    ) -> Result<Option<CompactionResultOutput>, std::io::Error> {
        let start = self.agent_message_count;
        let reason = self.on_turn_end(new_messages, usage, start)?;
        match reason {
            Some(r) => self.execute_compaction(r),
            None => Ok(None),
        }
    }

    fn run_compaction(
        &mut self,
        reason: CompactionReason,
    ) -> Result<Option<CompactionResultOutput>, std::io::Error> {
        let hooks = DefaultCompactionHooks;
        match self.compaction.compact(&self.entries, reason, &hooks) {
            Ok(output) => {
                let diagnostic = output.diagnostic();
                let split = self.entries.len() - output.kept_entries.len();
                let kept_indices: Vec<usize> = self
                    .agent_message_indices
                    .iter()
                    .skip(split)
                    .copied()
                    .collect();
                let kept_messages: Vec<AgentMessage> = output
                    .kept_entries
                    .iter()
                    .map(|e| e.message.clone())
                    .collect();

                let summary = CompactionSummaryMessage {
                    summary: output.summary_text.clone(),
                    first_kept_entry_id: output.first_kept_entry_id.clone(),
                    tokens_before: output.tokens_before,
                    tokens_after: output.tokens_after,
                };

                let compaction_id = format!("cmp-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed));
                let compaction_entry = SessionEntry::Compaction(CompactionEntry {
                    id: compaction_id.clone(),
                    parent_id: self.active_tip_entry_id.clone(),
                    timestamp: now_iso(),
                    summary: output.summary_text.clone(),
                    first_kept_entry_id: output.first_kept_entry_id.clone(),
                    tokens_before: output.tokens_before,
                    tokens_after: output.tokens_after,
                    summary_usage: None,
                });

                // Persist the compaction marker and its Leaf before mutating
                // in-memory state. Either both entries remain durable or both
                // are rolled back so the file and memory stay consistent.
                self.ensure_session_path_available()?;
                let checkpoint = self.writer.checkpoint()?;
                let append_result: Result<(), std::io::Error> = (|| {
                    self.append_entry(&compaction_entry)?;
                    self.append_leaf_for_tip(&compaction_id)
                })();
                if let Err(append_error) = append_result {
                    return Err(self.rollback_or_poison(checkpoint, append_error));
                }

                // Reset internal entries to [summary, ...kept]. The summary
                // must be included so that a subsequent compaction can see the
                // full context including earlier compaction summaries.
                let mut new_entries = Vec::with_capacity(1 + output.kept_entries.len());
                new_entries.push(Entry {
                    id: format!("sum-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed)),
                    message: AgentMessage::CompactionSummary(summary.clone()),
                });
                new_entries.extend(output.kept_entries);
                self.entries = new_entries;
                self.agent_message_indices = (0..=kept_indices.len()).collect();
                self.agent_message_count = 1 + kept_messages.len();

                // Advance the watermark so the next threshold check measures
                // tokens accumulated from this point forward.
                self.compaction_watermark_tokens = self.usage.as_usage().bucket_total_tokens();
                self.active_tip_entry_id = Some(compaction_id);

                // Build the new Agent buffer: [summary, ...kept].
                let mut new_agent_messages = Vec::with_capacity(1 + kept_messages.len());
                new_agent_messages.push(AgentMessage::CompactionSummary(summary.clone()));
                new_agent_messages.extend(kept_messages);
                Ok(Some(CompactionResultOutput {
                    summary,
                    new_agent_messages,
                    reason: output.reason,
                    tokens_before: output.tokens_before,
                    tokens_after: output.tokens_after,
                    first_kept_entry_id: output.first_kept_entry_id,
                    diagnostic,
                }))
            }
            Err(_) => {
                // Nothing to compact (too few entries) — no-op.
                Ok(None)
            }
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(crate) fn prepare_compaction(
        &self,
        context: &[AgentMessage],
        persisted_len: usize,
        include_new_messages: bool,
        tokens_before: u64,
    ) -> Result<Option<PreparedCompaction>, std::io::Error> {
        self.ensure_session_path_available()?;
        if persisted_len != self.agent_message_count || persisted_len > context.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "compaction preparation does not match the committed message boundary",
            ));
        }
        let end = if include_new_messages {
            context.len()
        } else {
            persisted_len
        };
        let new_messages = &context[persisted_len..end];
        let mut parent = self.active_tip_entry_id.clone();
        let mut prepared = Vec::new();
        let mut entries = self.entries.clone();
        let mut indices = self.agent_message_indices.clone();
        for (index, message) in new_messages.iter().enumerate() {
            if let AgentMessage::Llm(message) = message {
                let id = format!("msg-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed));
                let tracked = Entry {
                    id: id.clone(),
                    message: AgentMessage::Llm(message.clone()),
                };
                prepared.push((
                    SessionEntry::Message(MessageEntry {
                        id: id.clone(),
                        parent_id: parent.clone(),
                        timestamp: now_iso(),
                        message: message_for_session(message),
                    }),
                    tracked.clone(),
                ));
                parent = Some(id);
                entries.push(tracked);
                indices.push(persisted_len + index);
            }
        }
        let Some(split) = crate::compaction::find_cut(&entries) else {
            return Ok(None);
        };
        let kept_start = indices[split];
        let mut kept = context[kept_start..end].to_vec();
        crate::compaction::invalidate_usage(&mut kept);
        let mut kept_entries = entries[split..].to_vec();
        for entry in &mut kept_entries {
            crate::compaction::invalidate_usage(std::slice::from_mut(&mut entry.message));
        }
        Ok(Some(PreparedCompaction {
            compacted: context[..kept_start].to_vec(),
            kept,
            tail: context[end..].to_vec(),
            first_kept_entry_id: entries[split].id.clone(),
            tokens_before,
            prepared,
            kept_entries,
            expected_tip: self.active_tip_entry_id.clone(),
            kept_indices: indices[split..]
                .iter()
                .map(|index| 1 + index - kept_start)
                .collect(),
            usage: crate::harness::CodingHarness::aggregate_turn_usage(new_messages),
            user_count: new_messages
                .iter()
                .filter(|m| matches!(m, AgentMessage::Llm(Message::User(_))))
                .count() as u32,
        }))
    }

    /// Commit new completed messages and the compaction marker in one rollback
    /// unit. The caller has already validated the complete runtime candidate.
    pub(crate) fn commit_compaction(
        &mut self,
        plan: PreparedCompaction,
        summary: &str,
        summary_response: &opi_ai::message::AssistantMessage,
        reason: CompactionReason,
    ) -> Result<CompactionResultOutput, std::io::Error> {
        self.ensure_session_path_available()?;
        if self.active_tip_entry_id != plan.expected_tip {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "compaction preparation became stale",
            ));
        }
        let mut context = plan.candidate_context(summary);
        context.truncate(context.len() - plan.tail.len());
        let AgentMessage::CompactionSummary(summary_message) = &context[0] else {
            unreachable!()
        };
        let summary_message = summary_message.clone();
        let id = format!("cmp-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed));
        let parent_id = plan
            .prepared
            .last()
            .map(|(_, e)| e.id.clone())
            .or_else(|| self.active_tip_entry_id.clone());
        let marker = SessionEntry::Compaction(CompactionEntry {
            id: id.clone(),
            parent_id,
            timestamp: now_iso(),
            summary: summary.to_owned(),
            first_kept_entry_id: plan.first_kept_entry_id.clone(),
            tokens_before: plan.tokens_before,
            tokens_after: summary_message.tokens_after,
            summary_usage: Some(opi_agent::session::CompactionSummaryUsage {
                provider: summary_response.provider.clone(),
                model: summary_response.model.clone(),
                usage: summary_response.usage.clone(),
            }),
        });
        let checkpoint = self.writer.checkpoint()?;
        let appended = (|| {
            for (entry, _) in &plan.prepared {
                self.append_entry(entry)?;
            }
            self.append_entry(&marker)?;
            self.append_leaf_for_tip(&id)
        })();
        if let Err(error) = appended {
            return Err(self.rollback_or_poison(checkpoint, error));
        }
        if !plan.prepared.is_empty() {
            self.accumulate_prepared_usage(&plan.usage, plan.user_count);
        }
        self.accumulate_prepared_usage(&summary_response.usage, 0);
        self.entries = vec![Entry {
            id: format!("sum-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed)),
            message: AgentMessage::CompactionSummary(summary_message.clone()),
        }];
        self.entries.extend(plan.kept_entries);
        self.agent_message_count = context.len();
        self.agent_message_indices = vec![0];
        self.agent_message_indices.extend(plan.kept_indices);
        self.active_tip_entry_id = Some(id);
        self.compaction_watermark_tokens = self.usage.as_usage().bucket_total_tokens();
        let diagnostic = opi_agent::diagnostic::Diagnostic::new(
            opi_agent::diagnostic::Severity::Info, opi_agent::diagnostic::code::CODE_SESSION_COMPACTED,
            opi_agent::diagnostic::SOURCE_SESSION, "conversation compacted",
        ).details(serde_json::json!({"tokens_before":plan.tokens_before,"tokens_after":summary_message.tokens_after,"summary_source":"provider"}));
        Ok(CompactionResultOutput {
            summary: summary_message.clone(),
            new_agent_messages: context,
            reason,
            tokens_before: plan.tokens_before,
            tokens_after: summary_message.tokens_after,
            first_kept_entry_id: plan.first_kept_entry_id,
            diagnostic,
        })
    }

    fn accumulate_prepared_usage(&mut self, incoming: &Usage, user_count: u32) {
        let old = &self.usage;
        let merge = |old: Option<u64>, new: Option<u64>| match (old, new) {
            (None, None) => None,
            (old, new) => Some(old.unwrap_or(0).saturating_add(new.unwrap_or(0))),
        };
        self.usage = CumulativeUsage::from_totals(
            old.total_input_tokens()
                .saturating_add(u64::from(incoming.input_tokens)),
            old.total_output_tokens()
                .saturating_add(u64::from(incoming.output_tokens)),
            old.total_cache_read_tokens()
                .saturating_add(u64::from(incoming.cache_read_tokens)),
            old.total_cache_write_tokens()
                .saturating_add(u64::from(incoming.cache_write_tokens)),
            merge(
                old.total_cache_write_1h_tokens(),
                incoming.cache_write_1h_tokens,
            ),
            merge(old.total_reasoning_tokens(), incoming.reasoning_tokens),
            old.turn_count().saturating_add(user_count),
            u32::from(old.has_unknown_usage() || !incoming.is_reported()),
        );
    }

    pub(crate) fn persist_prepared_messages(
        &mut self,
        messages: &[AgentMessage],
        start: usize,
    ) -> Result<(), std::io::Error> {
        let old_usage = self.usage.clone();
        let usage = crate::harness::CodingHarness::aggregate_turn_usage(messages);
        self.on_turn_end(messages, &usage, start)?;
        self.usage = old_usage;
        if !messages.is_empty() {
            let user_count = messages
                .iter()
                .filter(|m| matches!(m, AgentMessage::Llm(Message::User(_))))
                .count() as u32;
            self.accumulate_prepared_usage(&usage, user_count);
        }
        Ok(())
    }

    pub fn session_path(&self) -> &Path {
        &self.session_path
    }

    /// Immutable binding stored with this session's validated durable prefix.
    pub fn runtime_input_binding(&self) -> &RuntimeInputBinding {
        &self.runtime_input_binding
    }

    pub fn usage(&self) -> &CumulativeUsage {
        &self.usage
    }

    pub fn compaction_engine(&self) -> &CompactionEngine {
        &self.compaction
    }

    /// Read-only view of the entries currently tracked for compaction.
    /// Exposed for tests that need to assert resume correctness.
    pub fn compaction_entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Append a Leaf pointer marking the selected active branch tip.
    pub fn append_leaf(&mut self, entry_id: &str) -> Result<(), std::io::Error> {
        self.ensure_session_path_available()?;
        let checkpoint = self.writer.checkpoint()?;
        if let Err(append_error) = self.append_leaf_for_tip(entry_id) {
            return Err(self.rollback_or_poison(checkpoint, append_error));
        }
        self.active_tip_entry_id = Some(entry_id.to_owned());
        Ok(())
    }

    pub fn append_extension_state(
        &mut self,
        state: serde_json::Value,
    ) -> Result<(), std::io::Error> {
        let entry = SessionEntry::ExtensionState(ExtensionStateEntry {
            id: format!("state-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed)),
            parent_id: self.active_tip_entry_id.clone(),
            timestamp: now_iso(),
            state,
        });
        self.append_single_entry(&entry)
    }

    /// Record a `model_change` entry parented to the current content tip
    /// **without** advancing it. Idle `set_model_validated` calls
    /// go through here so a later resume can observe the recorded model on the
    /// active branch. No `Leaf` is appended and `active_tip_entry_id` is
    /// unchanged: model changes are metadata attachments, not new
    /// conversational turns.
    ///
    /// `model` is the canonical `provider:model` spec; `input_source` records
    /// whether that canonical form was supplied directly or produced by
    /// normalizing a bare model input. The caller (the harness)
    /// owns bare-input normalization; the coordinator records the truthful
    /// source it is handed.
    pub fn append_model_change(
        &mut self,
        model: String,
        input_source: ModelInputSource,
    ) -> Result<(), std::io::Error> {
        let entry = SessionEntry::ModelChange(ModelChangeEntry {
            id: format!("model-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed)),
            parent_id: self.active_tip_entry_id.clone(),
            timestamp: now_iso(),
            model,
            input_source: Some(input_source),
        });
        self.append_single_entry(&entry)
    }

    /// Record a `thinking_level_change` entry parented to the current content
    /// tip **without** advancing it. Idle `set_thinking_level`
    /// calls go through here so a later resume can observe the recorded
    /// thinking level on the active branch. No `Leaf` is appended and
    /// `active_tip_entry_id` is unchanged.
    pub fn append_thinking_level_change(
        &mut self,
        level: ThinkingLevel,
    ) -> Result<(), std::io::Error> {
        let entry = SessionEntry::ThinkingLevelChange(ThinkingLevelChangeEntry {
            id: format!("thinking-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed)),
            parent_id: self.active_tip_entry_id.clone(),
            timestamp: now_iso(),
            level,
        });
        self.append_single_entry(&entry)
    }

    /// Record a `session_info` entry (session name) parented to the current
    /// content tip **without** advancing it. Idle `/name <name>`
    /// goes through here so a later resume observes the latest name on the
    /// active branch. No `Leaf` is appended and `active_tip_entry_id` is
    /// unchanged: session names are UI-visible metadata, not conversational
    /// turns, and never enter provider context.
    pub fn append_session_info(&mut self, name: String) -> Result<(), std::io::Error> {
        let entry = SessionEntry::SessionInfo(SessionInfoEntry {
            id: format!("info-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed)),
            parent_id: self.active_tip_entry_id.clone(),
            timestamp: now_iso(),
            name: name.clone(),
        });
        self.append_single_entry(&entry)?;
        self.name = Some(name);
        Ok(())
    }

    /// Record a `label` entry (add or remove) parented to the current content
    /// tip **without** advancing it. Idle `/label <label>` and
    /// `/unlabel <label>` go through here so a later resume observes the
    /// active label set on the active branch. The in-memory label set applies
    /// `Add`/`Remove` in append order with first-`Add` deduplication; the
    /// persisted entry records the raw action so reconstruct stays truthful.
    /// No `Leaf` is appended and `active_tip_entry_id` is unchanged. Labels
    /// are UI-visible metadata and never enter provider context.
    pub fn append_label(
        &mut self,
        label: String,
        action: LabelAction,
    ) -> Result<(), std::io::Error> {
        let entry = SessionEntry::Label(LabelEntry {
            id: format!("label-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed)),
            parent_id: self.active_tip_entry_id.clone(),
            timestamp: now_iso(),
            label: label.clone(),
            action,
        });
        self.append_single_entry(&entry)?;
        apply_label(&mut self.labels, &label, action);
        Ok(())
    }

    /// Latest session name on the active branch, if any.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Active label set on the active branch:
    /// `Add`/`Remove` applied in append order, deduplicated, first-`Add` order.
    pub fn labels(&self) -> &[String] {
        &self.labels
    }

    /// Entry id at the tip of the active branch. The
    /// last persisted Message/Compaction entry on the active branch.
    pub fn active_branch_id(&self) -> Option<&str> {
        self.active_tip_entry_id.as_deref()
    }

    fn append_leaf_for_tip(&mut self, entry_id: &str) -> Result<(), std::io::Error> {
        let entry = SessionEntry::Leaf(LeafEntry {
            id: format!("leaf-{}", ENTRY_SEQ.fetch_add(1, Ordering::Relaxed)),
            parent_id: Some(entry_id.to_owned()),
            timestamp: now_iso(),
            entry_id: entry_id.to_owned(),
        });
        self.append_entry(&entry)
    }

    /// Compute the cost summary from the accumulated usage and the model
    /// pricing table. Returns `None` if any turn has unknown usage or if no
    /// pricing is known for the model.
    ///
    /// This estimate is recomputed with the session's current pricing; it is
    /// neither persisted nor a sum of message-level `Usage.cost` snapshots.
    /// Persisted messages retain their original accounting, including any
    /// provider-reported total, independently of this estimate.
    pub fn cost_summary(&self) -> Option<opi_ai::stream::CostBreakdown> {
        self.cost_for_usage(&self.usage)
    }

    /// Apply this session's model pricing to observed or committed usage.
    pub(crate) fn cost_for_usage(
        &self,
        usage: &CumulativeUsage,
    ) -> Option<opi_ai::stream::CostBreakdown> {
        if usage.has_unknown_usage() {
            return None;
        }
        let pricing = self
            .model_pricing
            .as_ref()
            .map(|pricing| pricing.effective(usage.total_input_tokens()))
            .or_else(|| lookup_pricing(&self.model))?;
        Some(opi_ai::stream::calculate_cumulative_cost(usage, &pricing))
    }

    fn append_entry(&mut self, entry: &SessionEntry) -> Result<(), std::io::Error> {
        self.append_entries(std::iter::once(entry))
    }

    fn append_entries<'a>(
        &mut self,
        entries: impl IntoIterator<Item = &'a SessionEntry>,
    ) -> std::io::Result<()> {
        self.ensure_session_path_available()?;
        let path = &self.session_path;
        self.writer.append_batch(|batch| {
            for entry in entries {
                if !path.is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("session file missing: {}", path.display()),
                    ));
                }
                #[cfg(test)]
                if let Some(remaining) = self.append_failure_after.take() {
                    if remaining == 0 {
                        return Err(std::io::Error::other("injected session append failure"));
                    }
                    self.append_failure_after = Some(remaining - 1);
                }
                batch.append(entry)?;
                #[cfg(test)]
                if let Some(remaining) = self.post_write_sync_failure_after.take() {
                    if remaining == 0 {
                        return Err(std::io::Error::other(
                            "injected session sync failure after append write",
                        ));
                    }
                    self.post_write_sync_failure_after = Some(remaining - 1);
                }
            }
            Ok(())
        })
    }

    fn append_single_entry(&mut self, entry: &SessionEntry) -> Result<(), std::io::Error> {
        self.ensure_session_path_available()?;
        let checkpoint = self.writer.checkpoint()?;
        if let Err(append_error) = self.append_entry(entry) {
            return Err(self.rollback_or_poison(checkpoint, append_error));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn inject_append_failure_after_for_test(&mut self, successful_appends: usize) {
        self.append_failure_after = Some(successful_appends);
    }

    #[cfg(test)]
    pub(crate) fn inject_post_write_sync_failure_after_for_test(
        &mut self,
        successful_appends: usize,
    ) {
        self.post_write_sync_failure_after = Some(successful_appends);
    }

    fn rollback_to_checkpoint(&mut self, checkpoint: u64) -> Result<(), std::io::Error> {
        #[cfg(test)]
        if self.rollback_failure {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected session rollback failure",
            ));
        }
        self.writer.rollback_to(checkpoint)
    }

    fn rollback_or_poison(
        &mut self,
        checkpoint: u64,
        append_error: std::io::Error,
    ) -> std::io::Error {
        let Err(rollback_error) = self.rollback_to_checkpoint(checkpoint) else {
            return append_error;
        };
        let append_kind = append_error.kind();
        self.writer_poisoned = true;
        std::io::Error::new(
            append_kind,
            SessionBatchRollbackError {
                append_error,
                rollback_error,
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn inject_rollback_failure_for_test(&mut self) {
        self.rollback_failure = true;
    }

    fn ensure_session_path_available(&self) -> Result<(), std::io::Error> {
        if self.writer_poisoned {
            return Err(std::io::Error::other(
                "session writer is unavailable after rollback failure",
            ));
        }
        if self.session_path.is_file() {
            return Ok(());
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("session file missing: {}", self.session_path.display()),
        ))
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Update the model identity and its catalog-owned pricing atomically.
    pub fn set_cost_model(&mut self, model_spec: impl Into<String>, pricing: Option<ModelPricing>) {
        self.model = model_spec.into();
        self.model_pricing = pricing;
    }
}

// Preserve response accounting as part of the canonical message. Session
// cost summaries are derived separately from cumulative tokens and pricing.
fn message_for_session(message: &Message) -> Message {
    match message {
        Message::Assistant(assistant) => {
            let mut persisted = assistant.clone();
            for content in &mut persisted.content {
                if let AssistantContent::ToolCall { tool_call } = content {
                    tool_call.arguments = tool_arguments_for_session(&tool_call.arguments);
                }
            }
            Message::Assistant(persisted)
        }
        Message::ToolResult(tool_result) => Message::ToolResult(ToolResultMessage {
            not_executed: tool_result.not_executed,
            tool_call_id: tool_result.tool_call_id.clone(),
            tool_name: tool_result.tool_name.clone(),
            content: tool_result.content.clone(),
            details: tool_result
                .details
                .as_ref()
                .map(opi_agent::diagnostic::redact_public_value),
            is_error: tool_result.is_error,
            truncated: tool_result.truncated,
            timestamp_ms: tool_result.timestamp_ms,
        }),
        other => other.clone(),
    }
}

fn tool_arguments_for_session(arguments: &str) -> String {
    serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
        .map(|value| opi_agent::diagnostic::redact_public_value(&value))
        .and_then(|value| serde_json::to_string(&value).ok())
        .unwrap_or_else(|| "\"[REDACTED]\"".to_owned())
}

/// Apply a label `Add`/`Remove` action to an in-memory label set in append
/// order. `Add` pushes the label if it is not already present (first-`Add`
/// wins on position); `Remove` drops every occurrence. Mirrors the
/// `reconstruct_context` derivation so the live coordinator view and the
/// disk-derived view stay consistent.
fn apply_label(labels: &mut Vec<String>, label: &str, action: LabelAction) {
    match action {
        LabelAction::Add => {
            if !labels.iter().any(|existing| existing == label) {
                labels.push(label.to_owned());
            }
        }
        LabelAction::Remove => labels.retain(|existing| existing != label),
    }
}

/// Derive the live `(name, labels)` view for `open_existing` from the raw
/// session entries. Scans every entry in file order, considering only metadata
/// whose `parent_id` resolves to the active content chain — or accepting
/// rootless metadata when no content exists yet (the pre-first-turn case).
/// Latest `session_info` wins; `label` Add/Remove apply in append order with
/// first-`Add` deduplication. Mirrors the `reconstruct_context` derivation and
/// the `latest_extension_state_entry_for_active_branch` active-chain filter.
fn seed_metadata_from_entries(entries: &[SessionEntry]) -> (Option<String>, Vec<String>) {
    use std::collections::HashSet;

    let active_ids_vec = crate::session_cli::active_entry_ids(entries);
    let active_ids: HashSet<&str> = active_ids_vec.iter().map(String::as_str).collect();
    let on_active = |parent: &Option<String>| -> bool {
        match parent {
            // Pre-first-turn case: no active content yet, so rootless metadata
            // is on the (single empty) trunk.
            None => active_ids.is_empty(),
            Some(id) => active_ids.contains(id.as_str()),
        }
    };

    let mut name: Option<String> = None;
    let mut labels: Vec<String> = Vec::new();
    for entry in entries {
        match entry {
            SessionEntry::SessionInfo(s) if on_active(&s.parent_id) => {
                name = Some(s.name.clone());
            }
            SessionEntry::Label(l) if on_active(&l.parent_id) => {
                apply_label(&mut labels, &l.label, l.action);
            }
            _ => {}
        }
    }
    (name, labels)
}

fn content_entry_id(entry: &SessionEntry) -> Option<&str> {
    match entry {
        SessionEntry::Message(m) => Some(m.id.as_str()),
        SessionEntry::Compaction(c) => Some(c.id.as_str()),
        SessionEntry::Leaf(_) => None,
        SessionEntry::ExtensionState(_) => None,
        _ => None,
    }
}

pub fn latest_extension_state(entries: &[SessionEntry]) -> Option<serde_json::Value> {
    crate::session_cli::latest_extension_state_entry_for_active_branch(entries)
        .map(|entry| entry.state.clone())
}

/// Extract the numeric suffix from entry IDs like `msg-3` or `cmp-7`.
/// Returns 0 for entries that don't match the pattern.
fn entry_seq(id: &str) -> u64 {
    id.split_once('-')
        .and_then(|(_, rest)| rest.parse::<u64>().ok())
        .unwrap_or(0)
}

/// Advance the global `ENTRY_SEQ` past any IDs found in existing session
/// entries so resumed sessions don't produce duplicate IDs.
fn advance_seq_from_entries(entries: &[SessionEntry]) {
    let max_seq = entries
        .iter()
        .map(|e| entry_seq(e.entry_id()))
        .max()
        .unwrap_or(0);
    if max_seq > 0 {
        ENTRY_SEQ.fetch_max(max_seq + 1, Ordering::Relaxed);
    }
}
pub fn to_wire_result(out: &CompactionResultOutput) -> CompactionResult {
    CompactionResult {
        summary: out.summary.summary.clone(),
        first_kept_entry_id: out.first_kept_entry_id.clone(),
        tokens_before: out.tokens_before,
        tokens_after: out.tokens_after,
    }
}

fn generate_session_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let sequence = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{ts:x}-{sequence:x}")
}

fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = secs / 86400;
    let tod = secs % 86400;
    let h = tod / 3600;
    let m = (tod % 3600) / 60;
    let s = tod % 60;
    let (y, mo, d) = days_to_ymd(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

fn days_to_ymd(mut days: u64) -> (u64, u64, u64) {
    let mut year = 1970u64;
    loop {
        let diy = if is_leap(year) { 366 } else { 365 };
        if days < diy {
            break;
        }
        days -= diy;
        year += 1;
    }
    let md = [
        31,
        if is_leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 0u64;
    for &d in &md {
        if days < d {
            break;
        }
        days -= d;
        month += 1;
    }
    (year, month + 1, days + 1)
}

fn is_leap(y: u64) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}

#[cfg(test)]
mod tests {
    use opi_ai::stream::{Pricing, Usage};

    fn user_message(text: &str) -> opi_agent::message::AgentMessage {
        opi_agent::message::AgentMessage::Llm(opi_ai::message::Message::User(
            opi_ai::message::UserMessage {
                content: vec![opi_ai::message::InputContent::Text {
                    text: text.to_owned(),
                }],
                timestamp_ms: 0,
            },
        ))
    }

    #[test]
    fn prepared_compaction_preserves_non_execution_facts_on_disk_and_resume() {
        use opi_agent::message::AgentMessage;
        use opi_agent::session::{MessageEntry, SessionEntry, SessionReader};
        use opi_ai::message::{
            AssistantContent, Message, OutputContent, ToolCall, ToolNotExecutedReason,
            ToolResultMessage,
        };

        let dir = tempfile::tempdir().unwrap();
        let mut coordinator = super::SessionCoordinator::new_for_test(
            dir.path(),
            "/test",
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .unwrap();
        let mut assistant = opi_ai::test_support::base_assistant();
        assistant.stop_reason = opi_ai::stream::StopReason::ToolUse;
        assistant.content.push(AssistantContent::ToolCall {
            tool_call: ToolCall {
                id: "compaction-invalid".into(),
                name: "write".into(),
                arguments: "{".into(),
                namespace: None,
                arguments_error: None,
                signature: None,
            },
        });
        let context = vec![
            user_message("older request"),
            user_message(&"retained request ".repeat(10_000)),
            AgentMessage::Llm(Message::Assistant(assistant)),
            AgentMessage::Llm(Message::ToolResult(ToolResultMessage {
                tool_call_id: "compaction-invalid".into(),
                tool_name: "write".into(),
                content: vec![OutputContent::Text {
                    text: "invalid arguments".into(),
                }],
                details: Some(serde_json::json!({
                    "command": "OPI_PREPARED_SESSION_PRIVATE_CANARY",
                })),
                is_error: true,
                not_executed: Some(ToolNotExecutedReason::InvalidJson),
                truncated: false,
                timestamp_ms: 0,
            })),
        ];
        let prepared = coordinator
            .prepare_compaction(&context, 0, true, 40_000)
            .unwrap()
            .expect("the older request precedes the retained tail");
        coordinator
            .commit_compaction(
                prepared,
                "older request summary",
                &opi_ai::test_support::base_assistant(),
                opi_agent::session_event::CompactionReason::Threshold,
            )
            .unwrap();
        let path = coordinator.session_path().to_path_buf();
        let session_id = coordinator.session_id().to_owned();
        drop(coordinator);
        let (_, entries, recovery) = SessionReader::read_with_recovery(&path).unwrap();
        assert!(recovery.is_clean());
        let result = entries
            .iter()
            .find_map(|entry| match entry {
                SessionEntry::Message(MessageEntry {
                    message: Message::ToolResult(result),
                    ..
                }) => Some(result),
                _ => None,
            })
            .expect("prepared result was committed");
        assert_eq!(
            result.not_executed,
            Some(ToolNotExecutedReason::InvalidJson)
        );
        assert_eq!(result.details.as_ref().unwrap()["command"], "[REDACTED]");
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("OPI_PREPARED_SESSION_PRIVATE_CANARY")
        );

        let restored = opi_agent::session_context::reconstruct_context(&entries, &recovery);
        let reopened = super::SessionCoordinator::open_existing(
            path,
            session_id,
            &entries,
            restored.messages.len(),
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .unwrap();
        for messages in [
            restored.messages,
            reopened
                .compaction_entries()
                .iter()
                .map(|entry| entry.message.clone())
                .collect::<Vec<_>>(),
        ] {
            assert!(matches!(
                messages.first(),
                Some(AgentMessage::CompactionSummary(_))
            ));
            let result = messages.iter().find_map(|message| match message {
                AgentMessage::Llm(Message::ToolResult(result)) => Some(result),
                _ => None,
            });
            assert_eq!(
                result.expect("retained tool result").not_executed,
                Some(ToolNotExecutedReason::InvalidJson),
                "both durable context reconstruction and reopened compaction retain facts"
            );
        }
    }

    #[test]
    fn failed_leaf_append_keeps_active_tip_for_the_next_message_parent() {
        let dir = tempfile::tempdir().expect("session dir");
        let mut coordinator = super::SessionCoordinator::new_for_test(
            dir.path(),
            ".",
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("coordinator");
        coordinator
            .on_turn_end(&[user_message("first")], &Usage::default(), 0)
            .unwrap();
        let first_tip = coordinator.active_branch_id().unwrap().to_owned();
        coordinator
            .on_turn_end(&[user_message("second")], &Usage::default(), 1)
            .unwrap();
        let committed_tip = coordinator.active_branch_id().unwrap().to_owned();
        assert_ne!(first_tip, committed_tip);

        coordinator.inject_append_failure_after_for_test(0);
        assert!(coordinator.append_leaf(&first_tip).is_err());
        assert_eq!(coordinator.active_branch_id(), Some(committed_tip.as_str()));

        coordinator
            .on_turn_end(&[user_message("third")], &Usage::default(), 2)
            .unwrap();
        let (_, entries) =
            opi_agent::session::SessionReader::read_all(coordinator.session_path()).unwrap();
        let third = entries
            .iter()
            .find_map(|entry| match entry {
                opi_agent::session::SessionEntry::Message(message)
                    if matches!(
                        &message.message,
                        opi_ai::message::Message::User(user)
                            if matches!(
                                user.content.first(),
                                Some(opi_ai::message::InputContent::Text { text })
                                    if text == "third"
                            )
                    ) =>
                {
                    Some(message)
                }
                _ => None,
            })
            .expect("third message persisted");
        assert_eq!(third.parent_id.as_deref(), Some(committed_tip.as_str()));
    }

    #[test]
    fn post_write_leaf_failure_rolls_back_bytes_and_reopens_on_committed_tip() {
        let dir = tempfile::tempdir().expect("session dir");
        let mut coordinator = super::SessionCoordinator::new_for_test(
            dir.path(),
            ".",
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("coordinator");
        coordinator
            .on_turn_end(&[user_message("first")], &Usage::default(), 0)
            .unwrap();
        let first_tip = coordinator.active_branch_id().unwrap().to_owned();
        coordinator
            .on_turn_end(&[user_message("second")], &Usage::default(), 1)
            .unwrap();
        let committed_tip = coordinator.active_branch_id().unwrap().to_owned();
        let session_path = coordinator.session_path().to_owned();
        let session_id = coordinator.session_id().to_owned();
        let bytes_before = std::fs::read(&session_path).unwrap();
        coordinator.inject_post_write_sync_failure_after_for_test(0);

        let error = coordinator.append_leaf(&first_tip).unwrap_err();

        assert_eq!(
            error.to_string(),
            "injected session sync failure after append write"
        );
        assert_eq!(std::fs::read(&session_path).unwrap(), bytes_before);
        assert_eq!(coordinator.active_branch_id(), Some(committed_tip.as_str()));
        drop(coordinator);

        let (_, entries) = opi_agent::session::SessionReader::read_all(&session_path).unwrap();
        let mut reopened = super::SessionCoordinator::open_existing(
            session_path.clone(),
            session_id,
            &entries,
            2,
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("reopen rolled-back session");
        assert_eq!(reopened.active_branch_id(), Some(committed_tip.as_str()));
        reopened
            .on_turn_end(&[user_message("third")], &Usage::default(), 2)
            .unwrap();
        let third_tip = reopened.active_branch_id().unwrap().to_owned();
        let (_, entries) = opi_agent::session::SessionReader::read_all(&session_path).unwrap();
        let third = entries
            .iter()
            .find_map(|entry| match entry {
                opi_agent::session::SessionEntry::Message(message) if message.id == third_tip => {
                    Some(message)
                }
                _ => None,
            })
            .expect("third message persisted");
        assert_eq!(third.parent_id.as_deref(), Some(committed_tip.as_str()));
    }

    #[test]
    fn failed_leaf_rollback_preserves_both_errors_and_poisons_until_reopen() {
        let dir = tempfile::tempdir().expect("session dir");
        let mut coordinator = super::SessionCoordinator::new_for_test(
            dir.path(),
            ".",
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("coordinator");
        coordinator
            .on_turn_end(&[user_message("first")], &Usage::default(), 0)
            .unwrap();
        let first_tip = coordinator.active_branch_id().unwrap().to_owned();
        coordinator
            .on_turn_end(&[user_message("second")], &Usage::default(), 1)
            .unwrap();
        let committed_tip = coordinator.active_branch_id().unwrap().to_owned();
        let session_path = coordinator.session_path().to_owned();
        let session_id = coordinator.session_id().to_owned();
        coordinator.inject_post_write_sync_failure_after_for_test(0);
        coordinator.inject_rollback_failure_for_test();

        let error = coordinator.append_leaf(&first_tip).unwrap_err();

        assert_eq!(
            error.to_string(),
            "session batch append failed and rollback cleanup failed"
        );
        let failure = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<super::SessionBatchRollbackError>())
            .expect("append and rollback failures stay structurally observable");
        assert_eq!(error.kind(), failure.append_error().kind());
        assert_eq!(
            failure.append_error().to_string(),
            "injected session sync failure after append write"
        );
        assert_eq!(
            failure.rollback_error().to_string(),
            "injected session rollback failure"
        );
        assert_eq!(coordinator.active_branch_id(), Some(committed_tip.as_str()));
        let poisoned = coordinator
            .append_session_info("must not persist".to_owned())
            .unwrap_err();
        assert_eq!(
            poisoned.to_string(),
            "session writer is unavailable after rollback failure"
        );

        drop(coordinator);
        let (_, entries) = opi_agent::session::SessionReader::read_all(&session_path).unwrap();
        let mut reopened = super::SessionCoordinator::open_existing(
            session_path.clone(),
            session_id,
            &entries,
            1,
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("reopen reconstructs the uncertain durable leaf");
        assert_eq!(reopened.active_branch_id(), Some(first_tip.as_str()));
        reopened
            .on_turn_end(&[user_message("after reopen")], &Usage::default(), 1)
            .unwrap();
        let reopened_tip = reopened.active_branch_id().unwrap().to_owned();
        let (_, entries) = opi_agent::session::SessionReader::read_all(&session_path).unwrap();
        let message = entries
            .iter()
            .find_map(|entry| match entry {
                opi_agent::session::SessionEntry::Message(message)
                    if message.id == reopened_tip =>
                {
                    Some(message)
                }
                _ => None,
            })
            .expect("post-reopen message persisted");
        assert_eq!(message.parent_id.as_deref(), Some(first_tip.as_str()));
    }

    #[test]
    fn post_write_metadata_failure_rolls_back_before_live_or_reopened_state_changes() {
        let dir = tempfile::tempdir().expect("session dir");
        let mut coordinator = super::SessionCoordinator::new_for_test(
            dir.path(),
            ".",
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("coordinator");
        coordinator
            .on_turn_end(&[user_message("first")], &Usage::default(), 0)
            .unwrap();
        let session_path = coordinator.session_path().to_owned();
        let session_id = coordinator.session_id().to_owned();
        let bytes_before = std::fs::read(&session_path).unwrap();
        coordinator.inject_post_write_sync_failure_after_for_test(0);

        let error = coordinator
            .append_session_info("uncommitted name".to_owned())
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "injected session sync failure after append write"
        );
        assert_eq!(std::fs::read(&session_path).unwrap(), bytes_before);
        assert_eq!(coordinator.name(), None);
        drop(coordinator);

        let (_, entries) = opi_agent::session::SessionReader::read_all(&session_path).unwrap();
        let reopened = super::SessionCoordinator::open_existing(
            session_path,
            session_id,
            &entries,
            1,
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("reopen rolled-back metadata session");
        assert_eq!(reopened.name(), None);
    }

    #[test]
    fn post_write_compaction_leaf_failure_rolls_back_the_whole_compaction() {
        let dir = tempfile::tempdir().expect("session dir");
        let mut coordinator = super::SessionCoordinator::new_for_test(
            dir.path(),
            ".",
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("coordinator");
        coordinator
            .on_turn_end(
                &[
                    user_message("first"),
                    user_message("second"),
                    user_message("third"),
                    user_message("fourth"),
                ],
                &Usage::default(),
                0,
            )
            .unwrap();
        let committed_tip = coordinator.active_branch_id().unwrap().to_owned();
        let tracked_ids = coordinator
            .compaction_entries()
            .iter()
            .map(|entry| entry.id.clone())
            .collect::<Vec<_>>();
        let session_path = coordinator.session_path().to_owned();
        let session_id = coordinator.session_id().to_owned();
        let bytes_before = std::fs::read(&session_path).unwrap();
        coordinator.inject_post_write_sync_failure_after_for_test(1);

        let error = match coordinator
            .execute_compaction(opi_agent::session_event::CompactionReason::Manual)
        {
            Err(error) => error,
            Ok(_) => panic!("compaction leaf append must report the injected failure"),
        };

        assert_eq!(
            error.to_string(),
            "injected session sync failure after append write"
        );
        assert_eq!(std::fs::read(&session_path).unwrap(), bytes_before);
        assert_eq!(coordinator.active_branch_id(), Some(committed_tip.as_str()));
        assert_eq!(
            coordinator
                .compaction_entries()
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>(),
            tracked_ids
        );
        drop(coordinator);

        let (_, entries) = opi_agent::session::SessionReader::read_all(&session_path).unwrap();
        let reopened = super::SessionCoordinator::open_existing(
            session_path,
            session_id,
            &entries,
            4,
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("reopen rolled-back compaction session");
        assert_eq!(reopened.active_branch_id(), Some(committed_tip.as_str()));
    }

    #[test]
    fn failed_batch_rollback_preserves_append_error_and_poisons_coordinator() {
        let dir = tempfile::tempdir().expect("session dir");
        let mut coordinator = super::SessionCoordinator::new_for_test(
            dir.path(),
            ".",
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("coordinator");
        let session_path = coordinator.session_path().to_owned();
        let session_id = coordinator.session_id().to_owned();
        coordinator.inject_append_failure_after_for_test(1);
        coordinator.inject_rollback_failure_for_test();

        let error = coordinator
            .on_turn_end(
                &[user_message("persisted"), user_message("rejected")],
                &Usage::default(),
                0,
            )
            .expect_err("batch and rollback must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert_eq!(
            error.to_string(),
            "session batch append failed and rollback cleanup failed"
        );
        let failure = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<super::SessionBatchRollbackError>())
            .expect("append and rollback failures stay structurally observable");
        assert_eq!(
            failure.append_error().to_string(),
            "injected session append failure"
        );
        assert_eq!(
            failure.rollback_error().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            failure.rollback_error().to_string(),
            "injected session rollback failure"
        );

        let metadata_poisoned = coordinator
            .append_session_info("must not persist".to_owned())
            .expect_err("metadata writes must also reject a poisoned writer");
        assert_eq!(
            metadata_poisoned.to_string(),
            "session writer is unavailable after rollback failure"
        );
        let poisoned = coordinator
            .on_turn_end(&[user_message("must not persist")], &Usage::default(), 0)
            .expect_err("coordinator must reject writes after an incomplete rollback");
        assert_eq!(poisoned.kind(), std::io::ErrorKind::Other);
        assert_eq!(
            poisoned.to_string(),
            "session writer is unavailable after rollback failure"
        );

        drop(coordinator);
        let (_, entries) = opi_agent::session::SessionReader::read_all(&session_path).unwrap();
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry, opi_agent::session::SessionEntry::Message(_)))
                .count(),
            1,
            "the first append remained durable when rollback failed"
        );
        let mut reopened = super::SessionCoordinator::open_existing(
            session_path,
            session_id,
            &entries,
            1,
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("reopen poisoned session from its durable state");
        reopened
            .on_turn_end(&[user_message("recovered")], &Usage::default(), 1)
            .expect("reopening creates a fresh writable coordinator");
    }

    #[test]
    fn cost_summary_uses_exact_cumulative_totals_above_u32_max() {
        let dir = tempfile::tempdir().expect("session dir");
        let mut coordinator = super::SessionCoordinator::new_for_test(
            dir.path(),
            ".",
            opi_agent::compaction::CompactionConfig::default(),
            "test:model",
        )
        .expect("coordinator");
        let pricing = Pricing {
            input_cost_per_mtok: 1.0,
            ..Pricing::default()
        };
        coordinator.set_cost_model(
            "test:model",
            Some(opi_ai::ModelPricing::try_new(pricing, Vec::new()).unwrap()),
        );
        let turn = Usage::reported(u32::MAX, 0, 0, 0, None, None);
        coordinator.on_turn_end(&[], &turn, 0).expect("first turn");
        coordinator.on_turn_end(&[], &turn, 0).expect("second turn");

        let summary = coordinator.cost_summary().expect("known cost");

        let expected = (u64::from(u32::MAX) * 2) as f64 / 1_000_000.0;
        assert!((summary.input_cost - expected).abs() < 1e-9);
    }
}
