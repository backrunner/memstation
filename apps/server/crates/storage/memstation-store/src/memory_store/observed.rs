use super::*;
use crate::ingestion::windows::{Entry, Link, Window, Windows};
use crate::{ActorRecord, Observer};

#[derive(Debug)]
pub(super) struct Observed {
    pub stream_id: String,
    pub links: Vec<Link>,
    pub retired: bool,
}

impl State {
    pub(super) fn observed_step(&mut self, step: crate::IngestionStep<'_>) -> DomainResult<()> {
        let staging = matches!(step.outcome, crate::IngestionOutcome::Rebuilt(_));
        let generation = self
            .generations
            .values()
            .find(|g| {
                g.user_id == step.user_id
                    && g.workspace_id == step.workspace_id
                    && if staging {
                        g.generation_id == step.generation_id
                            && !g.is_active
                            && g.status == "building"
                    } else {
                        g.is_active
                    }
            })
            .map(|g| g.generation_id.as_str());
        if staging && generation.is_none() {
            return Err(DomainError::MemoryTaskObsolete);
        }
        let generation = generation.unwrap_or(step.generation_id);
        if !step.generation_id.is_empty() && generation != step.generation_id {
            return if staging {
                Err(DomainError::MemoryTaskObsolete)
            } else {
                Ok(())
            };
        }
        let id = if step.node_id.is_empty() {
            step.conversation_id
        } else {
            let Some(doc) = self.visible_documents().find(|d| {
                d.user_id == step.user_id
                    && d.workspace_id == step.workspace_id
                    && d.node_id == step.node_id
                    && d.generation_id == generation
            }) else {
                return if staging {
                    Err(DomainError::MemoryTaskObsolete)
                } else {
                    Ok(())
                };
            };
            &doc.conversation_id
        }
        .to_owned();
        let Some(win) = self.observed.get(&id).filter(|w| !w.retired) else {
            return if staging {
                Err(DomainError::MemoryTaskObsolete)
            } else {
                Ok(())
            };
        };
        let Some(conv) = self
            .conversations
            .get(&(step.user_id.to_owned(), id.clone()))
            .filter(|c| c.workspace_id == step.workspace_id && c.finalize_status != "active")
        else {
            return if staging {
                Err(DomainError::MemoryTaskObsolete)
            } else {
                Ok(())
            };
        };
        let stream = win.stream_id.clone();
        let nodes: Vec<_> = self
            .visible_documents()
            .filter(|d| {
                d.user_id == step.user_id
                    && d.workspace_id == step.workspace_id
                    && d.generation_id == generation
                    && d.conversation_id == id
                    && d.status == "active"
            })
            .map(|d| {
                (
                    d.node_id.clone(),
                    d.revision,
                    d.memory_type == MemoryType::Segment,
                )
            })
            .collect();
        let state = self.progress.entry(id).or_default();
        state.record(
            step,
            generation,
            &conv.summary_status,
            &conv.analysis_status,
            &nodes,
        )?;
        if staging {
            return Ok(());
        }
        if let Some(row) = self.streams.get_mut(&stream)
            && !generation.is_empty()
            && row.generation_id != generation
        {
            row.generation_id = generation.into();
            row.indexed_sequence = 0;
        }
        self.advance_prefix(&stream);
        Ok(())
    }

    /// Validate every closed window before mutating any progress or stream.
    pub(super) fn activate_observed(
        &mut self,
        user: &str,
        ws: &str,
        generation: &str,
    ) -> DomainResult<()> {
        let mut nodes: HashMap<&str, Vec<_>> = HashMap::new();
        for doc in self.visible_documents().filter(|d| {
            d.user_id == user
                && d.workspace_id == ws
                && d.generation_id == generation
                && d.status == "active"
        }) {
            nodes.entry(&doc.conversation_id).or_default().push((
                doc.node_id.clone(),
                doc.revision,
                doc.memory_type == MemoryType::Segment,
            ));
        }
        let mut changes = Vec::new();
        for c in self.conversations.values().filter(|c| {
            c.user_id == user
                && c.workspace_id == ws
                && !matches!(c.finalize_status.as_str(), "active" | "invalidated")
                && self
                    .observed
                    .get(&c.conversation_id)
                    .is_some_and(|w| !w.retired)
        }) {
            let mut progress = self
                .progress
                .get(&c.conversation_id)
                .cloned()
                .unwrap_or_default();
            progress.activate(
                generation,
                nodes
                    .get(c.conversation_id.as_str())
                    .map_or(&[], Vec::as_slice),
            )?;
            changes.push((c.conversation_id.clone(), progress));
        }
        self.progress.extend(changes);
        let mut ids = Vec::new();
        for (id, s) in self
            .streams
            .iter_mut()
            .filter(|(_, s)| s.user_id == user && s.workspace_id == ws)
        {
            s.generation_id = generation.into();
            s.indexed_sequence = 0;
            ids.push(id.clone());
        }
        for id in ids {
            self.advance_prefix(&id);
        }
        Ok(())
    }

    pub(super) fn advance_prefix(&mut self, id: &str) {
        let Some(stream) = self.streams.get_mut(id) else {
            return;
        };
        let Some(targets) = self.processing.get(id) else {
            return;
        };
        while stream.indexed_sequence < stream.accepted_sequence {
            let Some((_, window)) = targets.get(&(stream.indexed_sequence + 1)) else {
                break;
            };
            if !window.is_empty()
                && !self
                    .progress
                    .get(window)
                    .is_some_and(|p| p.complete && p.generation == stream.generation_id)
            {
                break;
            }
            stream.indexed_sequence += 1;
        }
    }

    pub(super) fn can_read_receipt(
        &self,
        access: &memstation_domain::AccessContext,
        e: &ReceiptEntry,
    ) -> bool {
        if e.user_id != access.user_id
            || e.receipt.workspace_id != access.workspace_id
            || e.receipt.partition_id != access.partition_id
        {
            return false;
        }
        access.is_admin
            || self
                .streams
                .get(&e.receipt.stream_id)
                .and_then(|s| self.integrations.get(&s.integration_id))
                .is_some_and(|grant| {
                    grant.user_id == access.user_id
                        && grant.workspace_id == access.workspace_id
                        && grant.agent_id == access.agent_id
                        && !grant.allowed_event_types.is_empty()
                })
    }

    pub(super) fn current_receipt(&self, saved: &IngestionReceipt) -> IngestionReceipt {
        let mut out = saved.clone();
        if let Some(stream) = self.streams.get(&out.stream_id) {
            out.generation_id = stream.generation_id.clone();
            out.indexed_sequence = stream.indexed_sequence;
            let pending = self
                .processing
                .get(&stream.stream_id)
                .and_then(|targets| targets.get(&(stream.indexed_sequence + 1)))
                .and_then(|(_, window)| self.progress.get(window));
            pending.unwrap_or(&Default::default()).apply(&mut out);
        }
        out
    }

    pub(super) fn authorize_observer(
        &self,
        observer: Observer<'_>,
        workspace: &str,
        integration: &str,
        space: &str,
        partition: &str,
        events: &[memstation_domain::SourceEvent],
    ) -> DomainResult<()> {
        let grant = self
            .integrations
            .get(integration)
            .filter(|i| {
                i.user_id == observer.user_id
                    && i.workspace_id == workspace
                    && i.agent_id == observer.agent_id
                    && i.external_space_id == space
            })
            .ok_or(DomainError::AccessDenied)?;
        ingestion::authorize(observer, partition, &grant.allowed_event_types, events)
    }

    pub(super) fn observe_actor(
        &self,
        uid: &str,
        namespace: &str,
        who: Option<&memstation_domain::SourceSpeaker>,
        staged: &mut HashMap<(String, String), ActorRecord>,
    ) -> DomainResult<String> {
        let Some(actor) = ingestion::actor(uid, namespace, who)? else {
            return Ok(String::new());
        };
        let key = (uid.to_owned(), actor.id.clone());
        if let Some(prior) = staged.get(&key).or_else(|| self.actors.get(&key))
            && (prior.kind != actor.kind || prior.status != "active")
        {
            return Err(DomainError::AccessDenied);
        }
        let id = actor.id.clone();
        staged.entry(key).or_insert(actor);
        Ok(id)
    }

    pub(super) fn load_windows(
        &self,
        stream: &StreamState,
        ids: &HashSet<String>,
    ) -> DomainResult<Windows> {
        let mut plan = Windows::new(stream.current_conversation_id.clone());
        for (id, state) in &self.observed {
            if state.retired
                || state.stream_id != stream.stream_id
                || (id != &plan.current && !state.links.iter().any(|l| ids.contains(&l.message_id)))
            {
                continue;
            }
            let old = self
                .conversations
                .get(&(stream.user_id.clone(), id.clone()))
                .filter(|c| {
                    c.workspace_id == stream.workspace_id && c.messages.len() == state.links.len()
                })
                .ok_or(DomainError::AccessConflict)?;
            let mut win = Window::loaded(
                id.clone(),
                old.agent_id.clone(),
                old.revision,
                old.finalize_status == "active",
            );
            for (link, message) in state.links.iter().zip(&old.messages) {
                win.restore(Entry {
                    link: link.clone(),
                    message: message.clone(),
                })?;
            }
            plan.rows.insert(id.clone(), win);
        }
        Ok(plan)
    }

    pub(super) fn apply_windows(&mut self, stream: &mut StreamState, plan: Windows) {
        let retired: HashSet<_> = plan
            .rows
            .values()
            .filter(|w| w.retired)
            .map(|w| w.id.as_str())
            .collect();
        if !retired.is_empty()
            && let Some(work) = self.processing.get_mut(&stream.stream_id)
        {
            let replacements: HashMap<_, _> = plan
                .rows
                .values()
                .filter(|w| !w.retired)
                .flat_map(|w| w.entries.iter().map(move |e| (&e.link.message_id, &w.id)))
                .collect();
            for (source, target) in work.values_mut() {
                if retired.contains(target.as_str()) {
                    *target = replacements
                        .get(&*source)
                        .copied()
                        .cloned()
                        .unwrap_or_default();
                }
            }
        }
        stream.current_conversation_id = plan.current;
        let uid = &stream.user_id;
        let ws = &stream.workspace_id;
        for (id, window) in plan.rows {
            if !window.changed() {
                continue;
            }
            let key = (uid.clone(), id.clone());
            let mut row = window.record(uid, ws, &stream.stream_id);
            if let Some(old) = self.conversations.get(&key) {
                row.created_at = old.created_at;
            }
            if let Some(event) = window.outbox(uid, ws) {
                self.outbox_events.insert(event.id.clone(), event);
            }
            if window.retired {
                for snapshot in self.snapshots.values_mut().filter(|s| {
                    s.user_id == *uid && s.workspace_id == *ws && s.conversation_id == id
                }) {
                    snapshot.content_status = "source_invalidated".into();
                }
            }
            let (links, messages) = window
                .entries
                .into_iter()
                .map(|item| (item.link, item.message))
                .unzip();
            row.messages = messages;
            self.conversations.insert(key, row);
            self.observed.insert(
                id,
                Observed {
                    stream_id: stream.stream_id.clone(),
                    links,
                    retired: window.retired,
                },
            );
        }
    }
}
