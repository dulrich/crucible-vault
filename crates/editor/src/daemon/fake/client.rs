//! The `DaemonClient` impl of [`FakeDaemon`]: one method per daemon request, each over the
//! fake's in-memory state (split out of `fake.rs`, plan tn-review-2026-11-28-remediation WP-R11).

use super::*;

impl DaemonClient for FakeDaemon {
    fn hello(&self) -> &HelloResult {
        &self.hello
    }

    fn write_note(
        &self,
        path: &str,
        content: &str,
        base_hash: &ContentHash,
    ) -> Result<ContentHash> {
        self.mutation("write_note", path)?;
        let mut g = self.lock()?;
        self.write_at(&mut g, path, content, base_hash, None)
    }

    fn write_note_by_id(
        &self,
        id: NoteId,
        path: &str,
        content: &str,
        base_hash: &ContentHash,
    ) -> Result<(ContentHash, String)> {
        self.mutation("write_note", path)?;
        let mut g = self.lock()?;
        match g.locate(id)? {
            NoteLocation::Live { path: at } => {
                let hash = self.write_at(&mut g, &at, content, base_hash, None)?;
                Ok((hash, at))
            }
            // D3: the "no file" base revives the same id at the request's path.
            NoteLocation::Gone { .. } if is_no_base(base_hash) => {
                let hash = self.write_at(&mut g, path, content, base_hash, Some(id))?;
                Ok((hash, path.to_owned()))
            }
            NoteLocation::Gone { .. } | NoteLocation::Unknown => {
                Err(DaemonError::NotFound(format!("note {}", id.0)))
            }
        }
    }

    fn bind_note(&self, path: &str) -> Result<NoteId> {
        let abs = vault_abs(&self.vault_root, path)?;
        let mut g = self.lock()?;
        g.assert_off_ui_thread("bind_note");
        if !abs.is_file() {
            return Err(DaemonError::NotFound(path.to_owned()));
        }
        g.id_of(path)
    }

    fn locate_note(&self, id: NoteId) -> Result<NoteLocation> {
        let g = self.lock()?;
        g.assert_off_ui_thread("locate_note");
        g.locate(id)
    }

    fn rename_by_id(&self, id: NoteId, to: &str) -> Result<String> {
        let live = match self.lock()?.locate(id)? {
            NoteLocation::Live { path } => path,
            _ => return Err(DaemonError::NotFound(format!("note {}", id.0))),
        };
        self.mutation("rename", &live)?;
        let mut g = self.lock()?;
        let out = self.rename_core(&mut g, &live, to)?;
        for n in out {
            emit(&mut g, n);
        }
        Ok(live)
    }

    fn create_note(&self, path: &str, content: &str) -> Result<String> {
        let abs = vault_abs(&self.vault_root, path)?;
        if abs.exists() {
            return Err(DaemonError::Protocol(format!("{path} exists")));
        }
        self.write_note(path, content, &no_base())?;
        Ok(path.to_owned())
    }

    /// Stand-in path (not the daemon's MD5 template): `<folder>/_attachments/<basename>/
    /// <content-hash prefix>_FAKE.<ext>` — deterministic, so identical bytes reuse one file.
    fn write_attachment(&self, note_path: &str, ext: &str, bytes: &[u8]) -> Result<String> {
        let (folder, file) = note_path.rsplit_once('/').unwrap_or(("", note_path));
        let base = file.strip_suffix(".md").unwrap_or(file);
        let h = ContentHash::of(bytes);
        let name = format!("{}_FAKE.{ext}", &h.as_str()[..16.min(h.as_str().len())]);
        let path = if folder.is_empty() {
            format!("_attachments/{base}/{name}")
        } else {
            format!("{folder}/_attachments/{base}/{name}")
        };
        let abs = vault_abs(&self.vault_root, &path)?;
        let mut g = self.lock()?;
        if !abs.exists() {
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&abs, bytes)?;
            let id = g.mint_fresh(&path)?;
            self.after_write(
                &mut g,
                FileChange {
                    hash: Some(h.as_str().to_owned()),
                    ..change(&path, ChangeKind::Created, Origin::Daemon, id)
                },
            )?;
        }
        Ok(path)
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.mutation("rename", from)?;
        let mut g = self.lock()?;
        for n in self.rename_core(&mut g, from, to)? {
            emit(&mut g, n);
        }
        Ok(())
    }

    fn delete(&self, path: &str) -> Result<()> {
        self.mutation("delete", path)?;
        let abs = vault_abs(&self.vault_root, path)?;
        let mut g = self.lock()?;
        std::fs::remove_file(&abs).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => DaemonError::NotFound(path.to_owned()),
            _ => DaemonError::Io(e),
        })?;
        self.retire_and_emit(&mut g, path)
    }

    fn delete_preview(&self, id: Option<NoteId>, path: &str) -> Result<DeletePreviewResult> {
        let at = self.live_path(id, path)?;
        let g = self.lock()?;
        let items = cv_index::delete_preview(&g.index.query(), &at)?;
        Ok(DeletePreviewResult {
            items: items
                .into_iter()
                .map(|(path, referenced_elsewhere)| DeletePreviewItem {
                    path,
                    referenced_elsewhere,
                })
                .collect(),
            path: id.map(|_| at),
        })
    }

    fn delete_note(
        &self,
        id: Option<NoteId>,
        path: &str,
        attachments: &[String],
        mode: DeleteMode,
    ) -> Result<DeleteNoteResult> {
        let at = self.live_path(id, path)?;
        let path = at.as_str();
        self.mutation("delete_note", path)?;
        let mut g = self.lock()?;
        self.remove_mode(&mut g, path, mode)?;
        let mut out = DeleteNoteResult {
            path: id.map(|_| at.clone()),
            removed: vec![path.to_owned()],
            skipped: Vec::new(),
        };
        for a in attachments {
            let shared = a == path || cv_index::referenced_elsewhere(&g.index.query(), a, path)?;
            if shared || self.remove_mode(&mut g, a, mode).is_err() {
                out.skipped.push(a.clone());
            } else {
                out.removed.push(a.clone());
            }
        }
        Ok(out)
    }

    fn actions_list(&self) -> Result<Vec<ActionInfo>> {
        Ok(self
            .lock()?
            .actions
            .values()
            .map(|(i, _)| i.clone())
            .collect())
    }

    fn run_action(&self, params: RunActionParams) -> Result<RunActionResult> {
        let (handler, deferred) = {
            let g = self.lock()?;
            let handler = g
                .actions
                .get(&params.action_id)
                .map(|(_, h)| Arc::clone(h))
                .ok_or_else(|| DaemonError::NotFound(params.action_id.clone()))?;
            let deferred = g.script.deferred_ids.contains(&params.action_id);
            (handler, deferred)
        };
        if deferred {
            return self.queue_deferred(params);
        }
        // The handler runs without the lock so it may call back into the fake.
        let outcome = handler(&params);
        let mut g = self.lock()?;
        let job_id = format!("fake-{}", g.next_job);
        g.next_job += 1;
        let job = terminal(job_id.clone(), outcome);
        let open_path = job.open_path.clone();
        g.jobs.insert(job_id.clone(), job.clone());
        emit(&mut g, Notification::JobUpdated(job));
        Ok(RunActionResult { job_id, open_path })
    }

    fn status(&self) -> Result<StatusResult> {
        let mut g = self.lock()?;
        g.script.host_status_calls += 1;
        if let Some(r) = &g.script.status_reply {
            return r.clone().map_err(|code| scripted_error(code, "status"));
        }
        Ok(StatusResult {
            hub: None,
            generation: g.index.generation()?,
            queue: BTreeMap::new(),
            config_errors: vec![],
            services: vec![],
            tracker_items: None,
            link_records: None,
            memory: None,
            intake: None,
            automation: None,
            role: None,
            sync: None,
        })
    }

    fn learned_hosts(&self) -> Result<Vec<cv_protocol::LearnedHost>> {
        let g = self.lock()?;
        if let Some(r) = &g.script.learned_reply {
            return r
                .clone()
                .map_err(|code| scripted_error(code, "learned_hosts"));
        }
        Ok(g.ids
            .learned_hosts()?
            .into_iter()
            .map(|h| cv_protocol::LearnedHost {
                host: h.host,
                publication: h.publication,
                first_ms: h.first_ms,
                evidence: h.evidence,
            })
            .collect())
    }

    fn image_description(&self, path: &str) -> Result<Option<String>> {
        let mut g = self.lock()?;
        g.script.description_calls.push(path.to_owned());
        match g.script.description_replies.get(path) {
            Some(r) => r
                .clone()
                .map_err(|code| scripted_error(code, "image_description")),
            None => Ok(None),
        }
    }

    fn views_list(&self) -> Result<ViewsListResult> {
        Ok(ViewsListResult {
            view_ids: self.lock()?.script.views.keys().cloned().collect(),
        })
    }

    fn view_run(
        &self,
        view_id: &str,
        this_path: Option<&str>,
        sort: Option<&cv_protocol::ViewSort>,
        select: Option<&cv_protocol::ViewSelect>,
    ) -> Result<ViewResult> {
        self.lock()?
            .script
            .run_view(view_id, this_path, sort, select)
    }

    fn lookup_currencies(&self) -> Result<Vec<cv_protocol::LookupCurrency>> {
        Ok(self.lookups()?.currencies)
    }

    fn lookup_geocode(&self, query: &str) -> Result<Vec<cv_protocol::LookupGeoResult>> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .lookups()?
            .places
            .into_iter()
            .filter(|p| p.label.to_lowercase().contains(&q))
            .collect())
    }

    fn lookup_models(&self, provider: &str) -> Result<cv_protocol::LookupModelsResult> {
        self.lookups()?
            .models
            .remove(provider)
            .ok_or_else(|| DaemonError::NotFound(provider.to_owned()))
    }

    fn search(&self, query: &str, limit: u32) -> Result<cv_protocol::SearchResult> {
        self.lock()?.script.run_search(query, limit)
    }

    fn tracker_item_set_status(&self, p: &cv_protocol::TrackerItemSetStatusParams) -> Result<()> {
        self.lock()?.script.set_status(p)
    }

    fn resolve_removals(
        &self,
        p: &cv_protocol::ResolveRemovalsParams,
    ) -> Result<cv_protocol::ResolveRemovalsResult> {
        self.lock()?.script.run_resolve(p)
    }

    fn next_fold_note(
        &self,
        p: &cv_protocol::NextFoldNoteParams,
    ) -> Result<cv_protocol::NextFoldNoteResult> {
        self.lock()?.script.run_next_fold(p)
    }

    fn intake_retry(&self, id: NoteId) -> Result<cv_protocol::IntakeRetryResult> {
        let mut g = self.lock()?;
        let path = g.live_path(id)?;
        Ok(g.script.run_retry(&path))
    }

    fn note_stages(&self, id: NoteId) -> Result<cv_protocol::NoteStagesResult> {
        let mut g = self.lock()?;
        let path = g.live_path(id)?;
        g.script.run_stages(&path)
    }

    fn note_set_bool(&self, p: &cv_protocol::NoteSetBoolParams) -> Result<()> {
        self.mutation("note_set_bool", &p.path)?;
        self.lock()?.script.record_bool(p);
        Ok(())
    }

    fn memory_report(&self, _report: &cv_protocol::MemoryReport) -> Result<()> {
        Ok(())
    }

    fn lookup_channels(&self, ids: &[String]) -> Result<Vec<cv_protocol::LookupChannel>> {
        let l = self.lookups()?;
        Ok(ids
            .iter()
            .filter_map(|id| {
                l.channels.get(id).map(|t| cv_protocol::LookupChannel {
                    id: id.clone(),
                    title: t.clone(),
                })
            })
            .collect())
    }

    fn subscribe(&self, topics: &[Topic]) -> Result<Receiver<Notification>> {
        let (tx, rx) = mpsc::channel();
        self.lock()?.subscriber = Some((topics.to_vec(), tx));
        Ok(rx)
    }

    fn vault_root(&self) -> &Path {
        &self.vault_root
    }

    fn index(&self) -> &LocalIndex {
        &self.local
    }

    fn state_db(&self) -> &Path {
        &self.state_db
    }
}

/// A scripted failure with JSON-RPC `code`.
fn scripted_error(code: i64, method: &str) -> DaemonError {
    DaemonError::Rpc(cv_protocol::RpcError {
        code,
        message: format!("scripted failure of {method}"),
        data: None,
    })
}
