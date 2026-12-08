//! Global SQLite ledger for personas, agents, and ordered session timelines.
//!
//! Lives at `$XDG_DATA_HOME/arferry/ledger.db` (or `$HOME/.local/share/arferry/ledger.db`),
//! overridable via `ARFERRY_HOME`. Read-only commands avoid creating the DB until the
//! first mutating command runs.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::model::{
    AgentDetail, AgentHop, AgentStatus, AgentSummary, CursorRecord, DeliveryHop, DeliveryRecord,
    LedgerDump, Persona, PersonaDetail, Runtime, SnapshotRecord,
};

pub const HOME_ENV: &str = "ARFERRY_HOME";
pub const SCHEMA_VERSION: u32 = 5;

#[derive(Debug, Clone)]
pub struct CursorUpdate<'a> {
    pub source_runtime: Runtime,
    pub source_session_id: &'a str,
    pub last_event_id: &'a str,
    pub last_event_hash: &'a str,
    pub events_seen: usize,
}

#[derive(Debug)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn from_env() -> Result<Self> {
        Ok(Self::at(crate::paths::xdg_data_dir(HOME_ENV, "arferry")?))
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join("ledger.db")
    }

    fn open_rw(&self) -> Result<Connection> {
        std::fs::create_dir_all(&self.root)
            .with_context(|| format!("creating {}", self.root.display()))?;
        let path = self.db_path();
        let mut conn =
            Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        configure_conn(&conn)?;
        migrate(&mut conn)?;
        Ok(conn)
    }

    fn open_existing(&self) -> Result<Option<Connection>> {
        let path = self.db_path();
        if !path.exists() {
            return Ok(None);
        }
        let mut conn =
            Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        configure_conn(&conn)?;
        let version: u32 = conn.query_row("pragma user_version", [], |row| row.get(0))?;
        if version < SCHEMA_VERSION {
            migrate(&mut conn)?;
        } else if version > SCHEMA_VERSION {
            bail!(
                "ledger {} has schema version {version}, newer than supported version {SCHEMA_VERSION}",
                path.display()
            );
        }
        Ok(Some(conn))
    }

    pub fn create_persona(
        &self,
        name: &str,
        notes: &str,
        prompt_path: Option<&Path>,
    ) -> Result<Persona> {
        let name = validate_name(name, "persona")?;
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let exists: bool = tx
            .query_row("select 1 from personas where name = ?1", [name], |_| {
                Ok(true)
            })
            .optional()?
            .unwrap_or(false);
        if exists {
            bail!("persona '{name}' already exists");
        }

        let id = new_id("per");
        let now = Utc::now().to_rfc3339();
        let prompt_str = prompt_path.map(|p| p.to_string_lossy().into_owned());
        tx.execute(
            "insert into personas (id, name, notes, prompt_path, created_at, updated_at)
             values (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, name, notes, prompt_str, now, now],
        )?;
        let persona = load_persona_by_id(&tx, &id)?;
        tx.commit()?;
        Ok(persona)
    }

    pub fn list_personas(&self) -> Result<Vec<Persona>> {
        let Some(conn) = self.open_existing()? else {
            return Ok(Vec::new());
        };
        let mut stmt = conn.prepare(
            "select id, name, notes, prompt_path, created_at, updated_at
             from personas
             order by updated_at desc, name asc",
        )?;
        let rows = stmt
            .query_map([], row_to_persona)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn show_persona(&self, id_or_name: &str) -> Result<PersonaDetail> {
        let Some(conn) = self.open_existing()? else {
            bail!("no persona matching '{id_or_name}'");
        };
        let persona = resolve_persona(&conn, id_or_name)?;
        let agents = load_agent_summaries(&conn, Some(&persona.id), None)?;
        Ok(PersonaDetail { persona, agents })
    }

    pub fn update_persona(
        &self,
        id_or_name: &str,
        notes: Option<&str>,
        prompt_path: Option<&Path>,
        clear_prompt: bool,
    ) -> Result<Persona> {
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = resolve_persona(&tx, id_or_name)?;

        let next_notes = notes.unwrap_or(&current.notes);
        let next_prompt: Option<String> = if clear_prompt {
            None
        } else if let Some(path) = prompt_path {
            Some(path.to_string_lossy().into_owned())
        } else {
            current
                .prompt_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
        };
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "update personas set notes = ?1, prompt_path = ?2, updated_at = ?3 where id = ?4",
            params![next_notes, next_prompt, now, current.id],
        )?;
        let updated = load_persona_by_id(&tx, &current.id)?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn rename_persona(&self, id_or_name: &str, new_name: &str) -> Result<Persona> {
        let new_name = validate_name(new_name, "persona")?;
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = resolve_persona(&tx, id_or_name)?;

        let clash: bool = tx
            .query_row(
                "select 1 from personas where name = ?1 and id != ?2",
                params![new_name, current.id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if clash {
            bail!("persona '{new_name}' already exists");
        }

        let now = Utc::now().to_rfc3339();
        tx.execute(
            "update personas set name = ?1, updated_at = ?2 where id = ?3",
            params![new_name, now, current.id],
        )?;
        let updated = load_persona_by_id(&tx, &current.id)?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn create_agent(
        &self,
        name: &str,
        persona: Option<&str>,
        initial_hops: &[(Runtime, String, Option<PathBuf>)],
    ) -> Result<AgentDetail> {
        let name = validate_name(name, "agent")?;
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let exists: bool = tx
            .query_row("select 1 from agents where name = ?1", [name], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if exists {
            bail!("agent '{name}' already exists");
        }

        let persona_id = match persona {
            Some(p) => Some(resolve_persona(&tx, p)?.id),
            None => None,
        };

        let id = new_id("ag");
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "insert into agents (id, name, persona_id, status, created_at, updated_at)
             values (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, name, persona_id, AgentStatus::Active.as_str(), now, now],
        )?;

        let mut seen = HashSet::new();
        let mut seq = 1u32;
        for (runtime, session_id, workspace) in initial_hops {
            if !seen.insert((*runtime, session_id.as_str())) {
                continue;
            }
            let ws_str = workspace.as_ref().map(|p| p.to_string_lossy().into_owned());
            tx.execute(
                "insert into agent_sessions (agent_id, seq, runtime, session_id, workspace, added_at)
                 values (?1, ?2, ?3, ?4, ?5, ?6)",
                params![id, seq, runtime.as_str(), session_id, ws_str, now],
            )?;
            seq += 1;
        }

        let detail = load_agent_detail(&tx, &id)?;
        tx.commit()?;
        Ok(detail)
    }

    /// Maps native `(runtime, session)` hops to the names of the agents that own them.
    pub fn session_owners(&self) -> Result<HashMap<(Runtime, String), Vec<String>>> {
        let Some(conn) = self.open_existing()? else {
            return Ok(HashMap::new());
        };
        let mut stmt = conn.prepare(
            "select s.runtime, s.session_id, a.name
             from agent_sessions s join agents a on a.id = s.agent_id
             order by a.name asc, s.seq asc",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut owners: HashMap<(Runtime, String), Vec<String>> = HashMap::new();
        for (runtime, session_id, agent_name) in rows {
            owners
                .entry((Runtime::parse(&runtime)?, session_id))
                .or_default()
                .push(agent_name);
        }
        Ok(owners)
    }

    pub fn list_agents(&self, status: Option<AgentStatus>) -> Result<Vec<AgentSummary>> {
        let Some(conn) = self.open_existing()? else {
            return Ok(Vec::new());
        };
        load_agent_summaries(&conn, None, status)
    }

    pub fn show_agent(&self, id_or_name: &str) -> Result<AgentDetail> {
        let Some(conn) = self.open_existing()? else {
            bail!("no agent matching '{id_or_name}'");
        };
        let agent_id = resolve_agent_id(&conn, id_or_name)?;
        load_agent_detail(&conn, &agent_id)
    }

    /// Attaches a session to an agent's timeline. Idempotent when already attached
    /// (unless `at` explicitly requests moving it to a different 1-based position).
    pub fn attach_session(
        &self,
        agent: &str,
        runtime: Runtime,
        session_id: &str,
        workspace: Option<&Path>,
        at: Option<usize>,
    ) -> Result<AgentDetail> {
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let agent_id = resolve_agent_id(&tx, agent)?;
        let mut hops = load_hops(&tx, &agent_id)?;

        let existing_idx = hops
            .iter()
            .position(|h| h.runtime == runtime && h.session_id == session_id);

        let now = Utc::now();
        if let Some(idx) = existing_idx {
            let Some(pos) = at else {
                let detail = load_agent_detail(&tx, &agent_id)?;
                tx.commit()?;
                return Ok(detail);
            };
            let target = clamp_insert_pos(pos, hops.len())?;
            let hop = hops.remove(idx);
            let insert_at = target.min(hops.len());
            hops.insert(insert_at, hop);
        } else {
            let new_hop = AgentHop {
                seq: 0,
                runtime,
                session_id: session_id.to_owned(),
                workspace: workspace.map(Path::to_path_buf),
                added_at: now,
            };
            match at {
                Some(pos) => {
                    let target = clamp_insert_pos(pos, hops.len() + 1)?;
                    hops.insert(target, new_hop);
                }
                None => hops.push(new_hop),
            }
        }

        rewrite_hops(&tx, &agent_id, &hops, now)?;
        let detail = load_agent_detail(&tx, &agent_id)?;
        tx.commit()?;
        Ok(detail)
    }

    /// Detaches a session (matched by exact id or unique prefix among the agent's hops).
    pub fn detach_session(
        &self,
        agent: &str,
        runtime_filter: Option<Runtime>,
        session_ref: &str,
    ) -> Result<AgentDetail> {
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let agent_id = resolve_agent_id(&tx, agent)?;
        let mut hops = load_hops(&tx, &agent_id)?;
        let idx = resolve_hop_index(&hops, runtime_filter, session_ref)?;
        let removed = hops.remove(idx);
        tx.execute(
            "delete from agent_cursors
             where agent_id = ?1 and source_runtime = ?2 and source_session_id = ?3",
            params![agent_id, removed.runtime.as_str(), removed.session_id],
        )?;
        tx.execute(
            "update agents
             set current_runtime = null, current_session_id = null
             where id = ?1 and current_runtime = ?2 and current_session_id = ?3",
            params![agent_id, removed.runtime.as_str(), removed.session_id],
        )?;
        rewrite_hops(&tx, &agent_id, &hops, Utc::now())?;
        let detail = load_agent_detail(&tx, &agent_id)?;
        tx.commit()?;
        Ok(detail)
    }

    /// Rearranges an agent's existing session hops into the given exact order.
    pub fn reorder_sessions(&self, agent: &str, session_refs: &[String]) -> Result<AgentDetail> {
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let agent_id = resolve_agent_id(&tx, agent)?;
        let hops = load_hops(&tx, &agent_id)?;

        if session_refs.len() != hops.len() {
            bail!(
                "reorder requires all {} attached session(s) for agent '{agent}' (got {})",
                hops.len(),
                session_refs.len()
            );
        }

        let mut used = vec![false; hops.len()];
        let mut reordered = Vec::with_capacity(hops.len());
        for sref in session_refs {
            let idx = resolve_hop_index(&hops, None, sref)?;
            if used[idx] {
                bail!("duplicate session '{sref}' in reorder list");
            }
            used[idx] = true;
            reordered.push(hops[idx].clone());
        }

        rewrite_hops(&tx, &agent_id, &reordered, Utc::now())?;
        let detail = load_agent_detail(&tx, &agent_id)?;
        tx.commit()?;
        Ok(detail)
    }

    pub fn set_agent_persona(&self, agent: &str, persona: Option<&str>) -> Result<AgentDetail> {
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let agent_id = resolve_agent_id(&tx, agent)?;
        let persona_id = match persona {
            Some(p) => Some(resolve_persona(&tx, p)?.id),
            None => None,
        };
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "update agents set persona_id = ?1, updated_at = ?2 where id = ?3",
            params![persona_id, now, agent_id],
        )?;
        let detail = load_agent_detail(&tx, &agent_id)?;
        tx.commit()?;
        Ok(detail)
    }

    pub fn rename_agent(&self, agent: &str, new_name: &str) -> Result<AgentDetail> {
        let new_name = validate_name(new_name, "agent")?;
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let agent_id = resolve_agent_id(&tx, agent)?;

        let clash: bool = tx
            .query_row(
                "select 1 from agents where name = ?1 and id != ?2",
                params![new_name, agent_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if clash {
            bail!("agent '{new_name}' already exists");
        }

        let now = Utc::now().to_rfc3339();
        tx.execute(
            "update agents set name = ?1, updated_at = ?2 where id = ?3",
            params![new_name, now, agent_id],
        )?;
        let detail = load_agent_detail(&tx, &agent_id)?;
        tx.commit()?;
        Ok(detail)
    }

    pub fn set_agent_status(&self, agent: &str, status: AgentStatus) -> Result<AgentDetail> {
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let agent_id = resolve_agent_id(&tx, agent)?;
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "update agents set status = ?1, updated_at = ?2 where id = ?3",
            params![status.as_str(), now, agent_id],
        )?;
        let detail = load_agent_detail(&tx, &agent_id)?;
        tx.commit()?;
        Ok(detail)
    }

    /// Sets (or clears) the agent's current target hop: its HEAD.
    pub fn set_current_target(
        &self,
        agent: &str,
        target: Option<(Runtime, &str)>,
    ) -> Result<AgentDetail> {
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let agent_id = resolve_agent_id(&tx, agent)?;
        let (runtime, session_id) = match target {
            Some((runtime, session_id)) => (Some(runtime.as_str()), Some(session_id)),
            None => (None, None),
        };
        tx.execute(
            "update agents
             set current_runtime = ?1, current_session_id = ?2, updated_at = ?3
             where id = ?4",
            params![runtime, session_id, Utc::now().to_rfc3339(), agent_id],
        )?;
        let detail = load_agent_detail(&tx, &agent_id)?;
        tx.commit()?;
        Ok(detail)
    }

    /// Combines N agents into a new one: union of their timelines in source order,
    /// sources recorded as parents and left untouched.
    pub fn merge_agents(&self, source_refs: &[String], new_name: &str) -> Result<AgentDetail> {
        if source_refs.len() < 2 {
            bail!("merge needs at least two source agents");
        }
        let name = validate_name(new_name, "agent")?;
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut sources = Vec::with_capacity(source_refs.len());
        for source_ref in source_refs {
            let id = resolve_agent_id(&tx, source_ref)?;
            if sources.contains(&id) {
                bail!("duplicate source agent '{source_ref}'");
            }
            sources.push(id);
        }
        let clash: bool = tx
            .query_row("select 1 from agents where name = ?1", [name], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if clash {
            bail!("agent '{name}' already exists");
        }

        let id = new_id("ag");
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "insert into agents (id, name, persona_id, status, created_at, updated_at)
             values (?1, ?2, null, 'active', ?3, ?3)",
            params![id, name, now],
        )?;

        let mut seen: HashSet<(Runtime, String)> = HashSet::new();
        let mut seq = 0u32;
        for source_id in &sources {
            for hop in load_hops(&tx, source_id)? {
                if !seen.insert((hop.runtime, hop.session_id.clone())) {
                    continue;
                }
                seq += 1;
                let workspace = hop
                    .workspace
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned());
                tx.execute(
                    "insert into agent_sessions
                        (agent_id, seq, runtime, session_id, workspace, added_at)
                     values (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        id,
                        seq,
                        hop.runtime.as_str(),
                        hop.session_id,
                        workspace,
                        now
                    ],
                )?;
            }
        }

        for source_id in &sources {
            tx.execute(
                "insert into agent_parents (agent_id, parent_agent_id) values (?1, ?2)",
                params![id, source_id],
            )?;
        }

        for source_id in &sources {
            copy_cursors(&tx, source_id, &id)?;
        }

        let detail = load_agent_detail(&tx, &id)?;
        tx.commit()?;
        Ok(detail)
    }

    /// Folds `child`'s timeline onto `parent`.
    ///
    /// Without `fork`, the parent gains the child's hops and the child agent is
    /// deleted. With `fork`, the child is kept and gains the parent's hops as ancestors.
    pub fn rebase_agent(&self, child: &str, parent: &str, fork: bool) -> Result<AgentDetail> {
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let child_id = resolve_agent_id(&tx, child)?;
        let parent_id = resolve_agent_id(&tx, parent)?;
        if child_id == parent_id {
            bail!("cannot rebase an agent onto itself");
        }

        let child_hops = load_hops(&tx, &child_id)?;
        let parent_hops = load_hops(&tx, &parent_id)?;

        // Parent hops first, then the child's new ones; duplicates keep the earliest.
        let mut combined = Vec::with_capacity(parent_hops.len() + child_hops.len());
        let mut seen = HashSet::new();
        for hop in parent_hops.iter().chain(child_hops.iter()) {
            if seen.insert((hop.runtime, hop.session_id.clone())) {
                combined.push(hop.clone());
            }
        }

        let now = Utc::now();
        if fork {
            rewrite_hops(&tx, &child_id, &combined, now)?;
            tx.execute(
                "insert or ignore into agent_parents (agent_id, parent_agent_id) values (?1, ?2)",
                params![child_id, parent_id],
            )?;
            copy_cursors(&tx, &parent_id, &child_id)?;
            prune_cursors(&tx, &child_id)?;
            let detail = load_agent_detail(&tx, &child_id)?;
            tx.commit()?;
            Ok(detail)
        } else {
            rewrite_hops(&tx, &parent_id, &combined, now)?;
            copy_cursors(&tx, &child_id, &parent_id)?;
            prune_cursors(&tx, &parent_id)?;
            tx.execute("delete from agents where id = ?1", [&child_id])?;
            let detail = load_agent_detail(&tx, &parent_id)?;
            tx.commit()?;
            Ok(detail)
        }
    }

    /// Indexes a snapshot written by `snapshot::Store`.
    pub fn upsert_snapshot(
        &self,
        digest: &crate::transcript::Digest,
        file: &str,
    ) -> Result<SnapshotRecord> {
        let Some(watermark) = crate::transcript::event_watermark(&digest.events) else {
            bail!(
                "cannot snapshot {}:{} with no events",
                digest.runtime.as_str(),
                digest.session_id
            );
        };
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "insert into session_snapshots
                (runtime, session_id, last_event_id, last_event_hash, events_seen, file, captured_at)
             values (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             on conflict(runtime, session_id) do update set
                last_event_id = excluded.last_event_id,
                last_event_hash = excluded.last_event_hash,
                events_seen = excluded.events_seen,
                file = excluded.file,
                captured_at = excluded.captured_at",
            params![
                digest.runtime.as_str(),
                digest.session_id,
                watermark.event_id,
                watermark.event_hash,
                watermark.events_seen as i64,
                file,
                Utc::now().to_rfc3339(),
            ],
        )?;
        let record =
            load_snapshot(&tx, digest.runtime, &digest.session_id)?.expect("snapshot just written");
        tx.commit()?;
        Ok(record)
    }

    /// Resolves an exact or unique-prefix session id against stored snapshots.
    pub fn find_snapshot(
        &self,
        runtime: Runtime,
        id_or_prefix: &str,
    ) -> Result<Option<SnapshotRecord>> {
        let Some(conn) = self.open_existing()? else {
            return Ok(None);
        };
        if let Some(exact) = load_snapshot(&conn, runtime, id_or_prefix)? {
            return Ok(Some(exact));
        }
        let mut stmt = conn.prepare(
            "select runtime, session_id, last_event_id, last_event_hash, events_seen, file, captured_at
             from session_snapshots
             where runtime = ?1 and substr(session_id, 1, length(?2)) = ?2
             order by session_id asc
             limit 10",
        )?;
        let matches = stmt
            .query_map(params![runtime.as_str(), id_or_prefix], row_to_snapshot)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        match matches.len() {
            0 => Ok(None),
            1 => Ok(Some(matches.into_iter().next().expect("one match"))),
            _ => {
                let ids: Vec<&str> = matches.iter().map(|m| m.session_id.as_str()).collect();
                bail!(
                    "ambiguous snapshot prefix '{id_or_prefix}': {}",
                    ids.join(", ")
                )
            }
        }
    }

    pub fn list_snapshots(&self) -> Result<Vec<SnapshotRecord>> {
        let Some(conn) = self.open_existing()? else {
            return Ok(Vec::new());
        };
        load_snapshots(&conn)
    }

    /// Records a committed handoff and the artifact file that holds its markdown.
    #[allow(clippy::too_many_arguments)]
    pub fn record_delivery(
        &self,
        agent_id: &str,
        target_runtime: &str,
        target_session_id: &str,
        hops: &[DeliveryHop],
        events: usize,
        artifact_id: &str,
        markdown_file: &str,
    ) -> Result<DeliveryRecord> {
        let hops_json = serde_json::to_string(hops)?;
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "insert or ignore into handoff_deliveries
                (artifact_id, agent_id, target_runtime, target_session_id,
                 hops_json, events, markdown_file, created_at)
             values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                artifact_id,
                agent_id,
                target_runtime,
                target_session_id,
                hops_json,
                events as i64,
                markdown_file,
                Utc::now().to_rfc3339(),
            ],
        )?;
        let record =
            load_delivery(&tx, Some(agent_id), artifact_id)?.expect("delivery just written");
        tx.commit()?;
        Ok(record)
    }

    pub fn list_deliveries(&self, agent_id: Option<&str>) -> Result<Vec<DeliveryRecord>> {
        let Some(conn) = self.open_existing()? else {
            return Ok(Vec::new());
        };
        let mut records = Vec::new();
        match agent_id {
            Some(aid) => {
                let mut stmt = conn.prepare(
                    "select d.artifact_id, d.agent_id, a.name, d.target_runtime, d.target_session_id,
                            d.hops_json, d.events, d.markdown_file, d.created_at
                     from handoff_deliveries d join agents a on a.id = d.agent_id
                     where d.agent_id = ?1
                     order by d.created_at desc",
                )?;
                for row in stmt.query_map([aid], row_to_delivery)? {
                    records.push(row?);
                }
            }
            None => {
                let mut stmt = conn.prepare(
                    "select d.artifact_id, d.agent_id, a.name, d.target_runtime, d.target_session_id,
                            d.hops_json, d.events, d.markdown_file, d.created_at
                     from handoff_deliveries d join agents a on a.id = d.agent_id
                     order by d.created_at desc",
                )?;
                for row in stmt.query_map([], row_to_delivery)? {
                    records.push(row?);
                }
            }
        }
        Ok(records)
    }

    pub fn find_delivery(
        &self,
        agent_id: Option<&str>,
        id_or_prefix: &str,
    ) -> Result<Option<DeliveryRecord>> {
        let Some(conn) = self.open_existing()? else {
            return Ok(None);
        };
        load_delivery(&conn, agent_id, id_or_prefix)
    }

    pub fn load_cursors_for_target(
        &self,
        agent_id: &str,
        target_runtime: &str,
        target_session_id: &str,
    ) -> Result<HashMap<(Runtime, String), CursorRecord>> {
        let Some(conn) = self.open_existing()? else {
            return Ok(HashMap::new());
        };
        let mut stmt = conn.prepare(
            "select agent_id, target_runtime, target_session_id,
                    source_runtime, source_session_id,
                    last_event_id, last_event_hash, events_seen, updated_at
             from agent_cursors
             where agent_id = ?1 and target_runtime = ?2 and target_session_id = ?3",
        )?;
        let rows = stmt
            .query_map(
                params![agent_id, target_runtime, target_session_id],
                row_to_cursor,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut map = HashMap::with_capacity(rows.len());
        for record in rows {
            map.insert(
                (record.source_runtime, record.source_session_id.clone()),
                record,
            );
        }
        Ok(map)
    }

    pub fn upsert_cursors(
        &self,
        agent_id: &str,
        target_runtime: &str,
        target_session_id: &str,
        updates: &[CursorUpdate<'_>],
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now().to_rfc3339();
        for upd in updates {
            tx.execute(
                "insert into agent_cursors (
                     agent_id, target_runtime, target_session_id,
                     source_runtime, source_session_id,
                     last_event_id, last_event_hash, events_seen, updated_at
                 ) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 on conflict (agent_id, target_runtime, target_session_id, source_runtime, source_session_id)
                 do update set
                     last_event_id = excluded.last_event_id,
                     last_event_hash = excluded.last_event_hash,
                     events_seen = excluded.events_seen,
                     updated_at = excluded.updated_at",
                params![
                    agent_id,
                    target_runtime,
                    target_session_id,
                    upd.source_runtime.as_str(),
                    upd.source_session_id,
                    upd.last_event_id,
                    upd.last_event_hash,
                    upd.events_seen as i64,
                    now,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn dump(&self) -> Result<LedgerDump> {
        let Some(conn) = self.open_existing()? else {
            return Ok(LedgerDump {
                schema_version: 0,
                personas: Vec::new(),
                agents: Vec::new(),
                cursors: Vec::new(),
                snapshots: Vec::new(),
            });
        };
        let schema_version: u32 = conn.query_row("pragma user_version", [], |row| row.get(0))?;
        let personas = self.list_personas()?;
        let mut stmt = conn.prepare("select id from agents order by updated_at desc, name asc")?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut agents = Vec::with_capacity(ids.len());
        for id in ids {
            agents.push(load_agent_detail(&conn, &id)?);
        }
        let cursors = load_cursors_for_agent(&conn, None)?;
        let snapshots = load_snapshots(&conn)?;
        Ok(LedgerDump {
            schema_version,
            personas,
            agents,
            cursors,
            snapshots,
        })
    }
}

fn configure_conn(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "pragma journal_mode = WAL;
         pragma foreign_keys = ON;
         pragma busy_timeout = 5000;",
    )?;
    Ok(())
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: u32 = tx.query_row("pragma user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        bail!("unsupported ledger schema version {version} (expected <= {SCHEMA_VERSION})");
    }
    if version < 1 {
        tx.execute_batch(
            "create table if not exists personas (
                id text primary key,
                name text not null unique,
                notes text not null default '',
                prompt_path text,
                created_at text not null,
                updated_at text not null
            );
            create table if not exists agents (
                id text primary key,
                name text not null unique,
                persona_id text references personas(id) on delete set null,
                status text not null default 'active',
                created_at text not null,
                updated_at text not null
            );
            create table if not exists agent_parents (
                agent_id text not null references agents(id) on delete cascade,
                parent_agent_id text not null references agents(id) on delete cascade,
                primary key (agent_id, parent_agent_id),
                check (agent_id != parent_agent_id)
            );
            create table if not exists agent_sessions (
                agent_id text not null references agents(id) on delete cascade,
                seq integer not null,
                runtime text not null,
                session_id text not null,
                workspace text,
                added_at text not null,
                primary key (agent_id, seq),
                unique (agent_id, runtime, session_id)
            );
            pragma user_version = 1;",
        )?;
    }
    if version < 2 {
        tx.execute_batch(
            "create table if not exists agent_cursors (
                agent_id text not null references agents(id) on delete cascade,
                target_runtime text not null,
                target_session_id text not null,
                source_runtime text not null,
                source_session_id text not null,
                last_event_id text not null,
                last_event_hash text not null,
                events_seen integer not null,
                updated_at text not null,
                primary key (agent_id, target_runtime, target_session_id, source_runtime, source_session_id)
            );
            pragma user_version = 2;",
        )?;
    }
    if version < 3 {
        tx.execute_batch(
            "alter table agents add column current_runtime text;
             alter table agents add column current_session_id text;
             pragma user_version = 3;",
        )?;
    }
    if version < 4 {
        tx.execute_batch(
            "create table if not exists session_snapshots (
                runtime text not null,
                session_id text not null,
                last_event_id text not null,
                last_event_hash text not null,
                events_seen integer not null,
                file text not null,
                captured_at text not null,
                primary key (runtime, session_id)
            );
            pragma user_version = 4;",
        )?;
    }
    if version < 5 {
        tx.execute_batch(
            "create table if not exists handoff_deliveries (
                artifact_id text primary key,
                agent_id text not null references agents(id) on delete cascade,
                target_runtime text not null,
                target_session_id text not null,
                hops_json text not null,
                events integer not null,
                markdown_file text not null,
                created_at text not null
            );
            pragma user_version = 5;",
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn validate_name<'a>(raw: &'a str, kind: &str) -> Result<&'a str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("{kind} name cannot be empty");
    }
    Ok(trimmed)
}

fn clamp_insert_pos(pos_1_based: usize, max_1_based: usize) -> Result<usize> {
    if pos_1_based == 0 {
        bail!("--at position is 1-based (must be >= 1)");
    }
    Ok((pos_1_based - 1).min(max_1_based))
}

fn rewrite_hops(
    tx: &Transaction<'_>,
    agent_id: &str,
    hops: &[AgentHop],
    now: DateTime<Utc>,
) -> Result<()> {
    tx.execute("delete from agent_sessions where agent_id = ?1", [agent_id])?;
    for (idx, hop) in hops.iter().enumerate() {
        let ws = hop
            .workspace
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        tx.execute(
            "insert into agent_sessions (agent_id, seq, runtime, session_id, workspace, added_at)
             values (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                agent_id,
                (idx + 1) as u32,
                hop.runtime.as_str(),
                hop.session_id,
                ws,
                hop.added_at.to_rfc3339(),
            ],
        )?;
    }
    tx.execute(
        "update agents set updated_at = ?1 where id = ?2",
        params![now.to_rfc3339(), agent_id],
    )?;
    Ok(())
}

/// Copies cursors between agents when both ends of the cursor still exist as hops.
/// Existing rows win; among copied rows the newest `updated_at` wins.
fn copy_cursors(tx: &Transaction<'_>, from_agent: &str, to_agent: &str) -> Result<()> {
    tx.execute(
        "insert or ignore into agent_cursors
            (agent_id, target_runtime, target_session_id, source_runtime, source_session_id,
             last_event_id, last_event_hash, events_seen, updated_at)
         select ?1, c.target_runtime, c.target_session_id, c.source_runtime, c.source_session_id,
                c.last_event_id, c.last_event_hash, c.events_seen, c.updated_at
         from agent_cursors c
         where c.agent_id = ?2
           and exists (select 1 from agent_sessions s
                       where s.agent_id = ?1 and s.runtime = c.target_runtime
                         and s.session_id = c.target_session_id)
           and exists (select 1 from agent_sessions s
                       where s.agent_id = ?1 and s.runtime = c.source_runtime
                         and s.session_id = c.source_session_id)
         order by c.updated_at desc",
        params![to_agent, from_agent],
    )?;
    Ok(())
}

/// Drops cursors whose target or source hop is no longer in the agent's timeline.
fn prune_cursors(tx: &Transaction<'_>, agent_id: &str) -> Result<()> {
    tx.execute(
        "delete from agent_cursors
         where agent_id = ?1
           and (not exists (select 1 from agent_sessions s
                            where s.agent_id = ?1 and s.runtime = target_runtime
                              and s.session_id = target_session_id)
             or not exists (select 1 from agent_sessions s
                            where s.agent_id = ?1 and s.runtime = source_runtime
                              and s.session_id = source_session_id))",
        [agent_id],
    )?;
    Ok(())
}

fn resolve_hop_index(
    hops: &[AgentHop],
    runtime_filter: Option<Runtime>,
    session_ref: &str,
) -> Result<usize> {
    let candidates: Vec<usize> = hops
        .iter()
        .enumerate()
        .filter(|(_, h)| runtime_filter.is_none_or(|rt| h.runtime == rt))
        .map(|(idx, _)| idx)
        .collect();

    if let Some(&exact) = candidates
        .iter()
        .find(|&&idx| hops[idx].session_id == session_ref)
    {
        return Ok(exact);
    }

    let prefix: Vec<usize> = candidates
        .into_iter()
        .filter(|&idx| hops[idx].session_id.starts_with(session_ref))
        .collect();

    match prefix.len() {
        0 => bail!("session '{session_ref}' is not attached to this agent"),
        1 => Ok(prefix[0]),
        _ => {
            let ids: Vec<&str> = prefix
                .iter()
                .map(|&idx| hops[idx].session_id.as_str())
                .collect();
            bail!(
                "ambiguous session prefix '{session_ref}' among attached hops: {}",
                ids.join(", ")
            );
        }
    }
}

fn resolve_persona(conn: &Connection, id_or_name: &str) -> Result<Persona> {
    if let Some(exact) = conn
        .query_row(
            "select id, name, notes, prompt_path, created_at, updated_at
             from personas
             where id = ?1 or name = ?1",
            [id_or_name],
            row_to_persona,
        )
        .optional()?
    {
        return Ok(exact);
    }

    let mut stmt = conn.prepare(
        "select id, name, notes, prompt_path, created_at, updated_at
         from personas
         where substr(id, 1, length(?1)) = ?1
         order by name asc
         limit 10",
    )?;
    let mut matches = stmt
        .query_map([id_or_name], row_to_persona)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    match matches.len() {
        0 => bail!("no persona matching '{id_or_name}'"),
        1 => Ok(matches.remove(0)),
        _ => {
            let names: Vec<&str> = matches.iter().map(|p| p.name.as_str()).collect();
            bail!(
                "ambiguous persona id prefix '{id_or_name}' matches: {}",
                names.join(", ")
            );
        }
    }
}

fn resolve_agent_id(conn: &Connection, id_or_name: &str) -> Result<String> {
    if let Some(id) = conn
        .query_row(
            "select id from agents where id = ?1 or name = ?1",
            [id_or_name],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok(id);
    }

    let mut stmt = conn.prepare(
        "select id, name from agents
         where substr(id, 1, length(?1)) = ?1
         order by name asc
         limit 10",
    )?;
    let mut matches = stmt
        .query_map([id_or_name], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    match matches.len() {
        0 => bail!("no agent matching '{id_or_name}'"),
        1 => Ok(matches.remove(0).0),
        _ => {
            let names: Vec<&str> = matches.iter().map(|(_, n)| n.as_str()).collect();
            bail!(
                "ambiguous agent id prefix '{id_or_name}' matches: {}",
                names.join(", ")
            );
        }
    }
}

fn load_persona_by_id(conn: &Connection, id: &str) -> Result<Persona> {
    conn.query_row(
        "select id, name, notes, prompt_path, created_at, updated_at
         from personas where id = ?1",
        [id],
        row_to_persona,
    )
    .map_err(Into::into)
}

fn load_hops(conn: &Connection, agent_id: &str) -> Result<Vec<AgentHop>> {
    let mut stmt = conn.prepare(
        "select seq, runtime, session_id, workspace, added_at
         from agent_sessions
         where agent_id = ?1
         order by seq asc",
    )?;
    let rows = stmt
        .query_map([agent_id], |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    rows.into_iter()
        .map(|(seq, rt, session_id, ws, added)| {
            Ok(AgentHop {
                seq,
                runtime: Runtime::parse(&rt)?,
                session_id,
                workspace: ws.map(PathBuf::from),
                added_at: parse_rfc3339(&added)?,
            })
        })
        .collect()
}

fn load_agent_detail(conn: &Connection, agent_id: &str) -> Result<AgentDetail> {
    let (id, name, persona_id, status_raw, created_raw, updated_raw, current_rt, current_sid) =
        conn.query_row(
            "select id, name, persona_id, status, created_at, updated_at,
                    current_runtime, current_session_id
             from agents where id = ?1",
            [agent_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )?;

    let persona = match persona_id {
        Some(pid) => Some(load_persona_by_id(conn, &pid)?),
        None => None,
    };

    let mut parent_stmt = conn.prepare(
        "select parent_agent_id from agent_parents
         where agent_id = ?1
         order by parent_agent_id asc",
    )?;
    let parent_ids = parent_stmt
        .query_map([&id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let hops = load_hops(conn, &id)?;
    let cursors = load_cursors_for_agent(conn, Some(&id))?;
    let current_target = match (current_rt, current_sid) {
        (Some(rt), Some(sid)) => Some(crate::model::AgentTarget {
            runtime: Runtime::parse(&rt)?,
            session_id: sid,
        }),
        _ => None,
    };

    Ok(AgentDetail {
        id,
        name,
        status: AgentStatus::parse(&status_raw)?,
        persona,
        current_target,
        parent_ids,
        hops,
        cursors,
        created_at: parse_rfc3339(&created_raw)?,
        updated_at: parse_rfc3339(&updated_raw)?,
    })
}

fn load_cursors_for_agent(conn: &Connection, agent_id: Option<&str>) -> Result<Vec<CursorRecord>> {
    let mut rows = Vec::new();
    match agent_id {
        Some(aid) => {
            let mut stmt = conn.prepare(
                "select agent_id, target_runtime, target_session_id,
                        source_runtime, source_session_id,
                        last_event_id, last_event_hash, events_seen, updated_at
                 from agent_cursors
                 where agent_id = ?1
                 order by updated_at desc, source_session_id asc",
            )?;
            for row in stmt.query_map([aid], row_to_cursor)? {
                rows.push(row?);
            }
        }
        None => {
            let mut stmt = conn.prepare(
                "select agent_id, target_runtime, target_session_id,
                        source_runtime, source_session_id,
                        last_event_id, last_event_hash, events_seen, updated_at
                 from agent_cursors
                 order by updated_at desc, agent_id asc, source_session_id asc",
            )?;
            for row in stmt.query_map([], row_to_cursor)? {
                rows.push(row?);
            }
        }
    }
    Ok(rows)
}

fn load_delivery(
    conn: &Connection,
    agent_id: Option<&str>,
    id_or_prefix: &str,
) -> Result<Option<DeliveryRecord>> {
    let sql_exact =
        "select d.artifact_id, d.agent_id, a.name, d.target_runtime, d.target_session_id,
                            d.hops_json, d.events, d.markdown_file, d.created_at
                     from handoff_deliveries d join agents a on a.id = d.agent_id
                     where d.artifact_id = ?1";
    let exact = conn
        .query_row(sql_exact, [id_or_prefix], row_to_delivery)
        .optional()?;
    if let Some(record) = exact {
        return Ok(Some(record));
    }

    let mut stmt = conn.prepare(
        "select d.artifact_id, d.agent_id, a.name, d.target_runtime, d.target_session_id,
                d.hops_json, d.events, d.markdown_file, d.created_at
         from handoff_deliveries d join agents a on a.id = d.agent_id
         where substr(d.artifact_id, 1, length(?1)) = ?1
           and (?2 is null or d.agent_id = ?2)
         order by d.created_at desc
         limit 10",
    )?;
    let matches = stmt
        .query_map(params![id_or_prefix, agent_id], row_to_delivery)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches.into_iter().next().expect("one match"))),
        _ => {
            let ids: Vec<&str> = matches.iter().map(|m| m.artifact_id.as_str()).collect();
            bail!(
                "ambiguous artifact prefix '{id_or_prefix}': {}",
                ids.join(", ")
            )
        }
    }
}

fn row_to_delivery(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeliveryRecord> {
    let hops_json: String = row.get(5)?;
    let hops: Vec<DeliveryHop> = serde_json::from_str(&hops_json)
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
    let events: i64 = row.get(6)?;
    let created_raw: String = row.get(8)?;
    let created_at = DateTime::parse_from_rfc3339(&created_raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
    Ok(DeliveryRecord {
        artifact_id: row.get(0)?,
        agent_id: row.get(1)?,
        agent_name: row.get(2)?,
        target_runtime: row.get(3)?,
        target_session_id: row.get(4)?,
        hops,
        events: events.max(0) as usize,
        markdown_file: row.get(7)?,
        created_at,
    })
}

fn load_snapshots(conn: &Connection) -> Result<Vec<SnapshotRecord>> {
    let mut stmt = conn.prepare(
        "select runtime, session_id, last_event_id, last_event_hash, events_seen, file, captured_at
         from session_snapshots
         order by captured_at desc",
    )?;
    let rows = stmt
        .query_map([], row_to_snapshot)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_snapshot(
    conn: &Connection,
    runtime: Runtime,
    session_id: &str,
) -> Result<Option<SnapshotRecord>> {
    Ok(conn
        .query_row(
            "select runtime, session_id, last_event_id, last_event_hash, events_seen, file, captured_at
             from session_snapshots
             where runtime = ?1 and session_id = ?2",
            params![runtime.as_str(), session_id],
            row_to_snapshot,
        )
        .optional()?)
}

fn row_to_snapshot(row: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotRecord> {
    let runtime_raw: String = row.get(0)?;
    let runtime = Runtime::parse(&runtime_raw)
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(err.into()))?;
    let events_seen: i64 = row.get(4)?;
    let captured_raw: String = row.get(6)?;
    let captured_at = DateTime::parse_from_rfc3339(&captured_raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
    Ok(SnapshotRecord {
        runtime,
        session_id: row.get(1)?,
        last_event_id: row.get(2)?,
        last_event_hash: row.get(3)?,
        events_seen: events_seen.max(0) as usize,
        file: row.get(5)?,
        captured_at,
    })
}

fn row_to_cursor(row: &rusqlite::Row<'_>) -> rusqlite::Result<CursorRecord> {
    let source_rt_raw: String = row.get(3)?;
    let source_runtime = Runtime::parse(&source_rt_raw)
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(err.into()))?;
    let events_seen: i64 = row.get(7)?;
    let updated_raw: String = row.get(8)?;
    let updated_at = DateTime::parse_from_rfc3339(&updated_raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
    Ok(CursorRecord {
        agent_id: row.get(0)?,
        target_runtime: row.get(1)?,
        target_session_id: row.get(2)?,
        source_runtime,
        source_session_id: row.get(4)?,
        last_event_id: row.get(5)?,
        last_event_hash: row.get(6)?,
        events_seen: events_seen.max(0) as usize,
        updated_at,
    })
}

fn load_agent_summaries(
    conn: &Connection,
    persona_id: Option<&str>,
    status: Option<AgentStatus>,
) -> Result<Vec<AgentSummary>> {
    let mut hop_stmt = conn.prepare(
        "select agent_id, runtime, session_id from agent_sessions order by agent_id asc, seq asc",
    )?;
    let mut hops_by_agent: HashMap<String, Vec<(Runtime, String)>> = HashMap::new();
    let hop_rows = hop_stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in hop_rows {
        let (aid, rt, sid) = row?;
        hops_by_agent
            .entry(aid)
            .or_default()
            .push((Runtime::parse(&rt)?, sid));
    }

    let mut stmt = conn.prepare(
        "select a.id, a.name, a.status, p.name, a.updated_at, a.persona_id
         from agents a
         left join personas p on p.id = a.persona_id
         order by a.updated_at desc, a.name asc",
    )?;
    let raw_rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut out = Vec::new();
    for (id, name, status_raw, persona_name, updated_raw, pid) in raw_rows {
        if let Some(filter_pid) = persona_id
            && pid.as_deref() != Some(filter_pid)
        {
            continue;
        }
        let parsed_status = AgentStatus::parse(&status_raw)?;
        if let Some(filter_status) = status
            && parsed_status != filter_status
        {
            continue;
        }
        let hops = hops_by_agent.get(&id);
        let hop_count = hops.map_or(0, Vec::len);
        let latest = hops.and_then(|v| v.last());
        out.push(AgentSummary {
            id,
            name,
            status: parsed_status,
            persona: persona_name,
            hop_count,
            latest_runtime: latest.map(|(rt, _)| *rt),
            latest_session: latest.map(|(_, sid)| sid.clone()),
            updated_at: parse_rfc3339(&updated_raw)?,
        });
    }
    Ok(out)
}

fn row_to_persona(row: &rusqlite::Row<'_>) -> rusqlite::Result<Persona> {
    let created_raw: String = row.get(4)?;
    let updated_raw: String = row.get(5)?;
    let created_at = DateTime::parse_from_rfc3339(&created_raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
    let updated_at = DateTime::parse_from_rfc3339(&updated_raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;

    Ok(Persona {
        id: row.get(0)?,
        name: row.get(1)?,
        notes: row.get(2)?,
        prompt_path: row.get::<_, Option<String>>(3)?.map(PathBuf::from),
        created_at,
        updated_at,
    })
}

fn parse_rfc3339(raw: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(raw)
        .with_context(|| format!("invalid timestamp '{raw}'"))?
        .with_timezone(&Utc))
}

fn new_id(prefix: &str) -> String {
    let mut buf = [0u8; 8];
    if let Ok(mut urandom) = std::fs::File::open("/dev/urandom")
        && urandom.read_exact(&mut buf).is_ok()
    {
        return format!("{prefix}_{}", hex_encode(&buf));
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}_{:016x}", nanos as u64)
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_store_reads_cleanly_without_creating_db() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());

        assert!(store.list_agents(None).expect("agents").is_empty());
        assert!(store.list_personas().expect("personas").is_empty());
        assert_eq!(store.dump().expect("dump").schema_version, 0);
        assert!(!store.db_path().exists());
    }

    #[test]
    fn persona_crud_and_rename_work() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());

        let created = store
            .create_persona("kobo", "Kobo maintainer", Some(Path::new("/tmp/kobo.md")))
            .expect("create");
        assert!(created.id.starts_with("per_"));
        assert_eq!(created.name, "kobo");

        let updated = store
            .update_persona(&created.id[..10], Some("Updated notes"), None, true)
            .expect("update");
        assert_eq!(updated.notes, "Updated notes");
        assert!(updated.prompt_path.is_none());

        let renamed = store.rename_persona("kobo", "kobo-core").expect("rename");
        assert_eq!(renamed.name, "kobo-core");
        assert_eq!(renamed.id, created.id);
        assert_eq!(store.list_personas().expect("list").len(), 1);
    }

    #[test]
    fn agent_timeline_attach_detach_and_reorder_are_consistent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());

        let detail = store
            .create_agent(
                "kobo-run",
                None,
                &[(
                    Runtime::OpenCode,
                    "ses_a111".to_owned(),
                    Some(PathBuf::from("/repo/kobo")),
                )],
            )
            .expect("create agent");
        assert!(detail.persona.is_none());
        assert_eq!(detail.hops.len(), 1);

        // Idempotent attach does not duplicate.
        let same = store
            .attach_session("kobo-run", Runtime::OpenCode, "ses_a111", None, None)
            .expect("idempotent");
        assert_eq!(same.hops.len(), 1);

        // Append agy hop, then insert another opencode hop at position 2.
        store
            .attach_session(
                "kobo-run",
                Runtime::Agy,
                "bbbb2222-0000",
                Some(Path::new("/repo/kobo")),
                None,
            )
            .expect("attach agy");
        let after_insert = store
            .attach_session("kobo-run", Runtime::OpenCode, "ses_c333", None, Some(2))
            .expect("insert at 2");
        assert_eq!(
            after_insert
                .hops
                .iter()
                .map(|h| (h.seq, h.session_id.as_str()))
                .collect::<Vec<_>>(),
            [(1, "ses_a111"), (2, "ses_c333"), (3, "bbbb2222-0000")]
        );

        // Reorder using prefixes.
        let reordered = store
            .reorder_sessions(
                "kobo-run",
                &[
                    "bbbb2222".to_owned(),
                    "ses_a111".to_owned(),
                    "ses_c333".to_owned(),
                ],
            )
            .expect("reorder");
        assert_eq!(
            reordered
                .hops
                .iter()
                .map(|h| (h.seq, h.session_id.as_str()))
                .collect::<Vec<_>>(),
            [(1, "bbbb2222-0000"), (2, "ses_a111"), (3, "ses_c333")]
        );

        // Incomplete reorder fails atomically without mutating seq.
        assert!(
            store
                .reorder_sessions("kobo-run", &["bbbb2222".to_owned()])
                .is_err()
        );

        // Detach middle hop re-packs seq to 1..=2.
        let detached = store
            .detach_session("kobo-run", None, "ses_a111")
            .expect("detach");
        assert_eq!(
            detached
                .hops
                .iter()
                .map(|h| (h.seq, h.session_id.as_str()))
                .collect::<Vec<_>>(),
            [(1, "bbbb2222-0000"), (2, "ses_c333")]
        );
    }

    #[test]
    fn agent_can_attach_and_clear_persona_and_change_status() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());

        store
            .create_persona("backend", "API work", None)
            .expect("persona");
        store.create_agent("worker", None, &[]).expect("agent");

        let attached = store
            .set_agent_persona("worker", Some("backend"))
            .expect("set persona");
        assert_eq!(
            attached.persona.as_ref().map(|p| p.name.as_str()),
            Some("backend")
        );

        let persona_detail = store.show_persona("backend").expect("show persona");
        assert_eq!(persona_detail.agents.len(), 1);
        assert_eq!(persona_detail.agents[0].name, "worker");

        let parked = store
            .set_agent_status("worker", AgentStatus::Parked)
            .expect("park");
        assert_eq!(parked.status, AgentStatus::Parked);

        assert_eq!(
            store.list_agents(Some(AgentStatus::Active)).unwrap().len(),
            0
        );
        assert_eq!(
            store.list_agents(Some(AgentStatus::Parked)).unwrap().len(),
            1
        );

        let cleared = store.set_agent_persona("worker", None).expect("clear");
        assert!(cleared.persona.is_none());

        let dump = store.dump().expect("dump");
        assert_eq!(dump.schema_version, SCHEMA_VERSION);
        assert_eq!(dump.personas.len(), 1);
        assert_eq!(dump.agents.len(), 1);
    }

    #[test]
    fn cursors_upsert_read_and_migrate_from_v1() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("ledger.db");
        // Seed a v1 database manually to verify automatic v1 -> v2 migration.
        {
            let conn = Connection::open(&db).expect("open v1");
            conn.execute_batch(
                "create table personas (
                    id text primary key, name text not null unique,
                    notes text not null default '', prompt_path text,
                    created_at text not null, updated_at text not null
                );
                create table agents (
                    id text primary key, name text not null unique,
                    persona_id text, status text not null default 'active',
                    created_at text not null, updated_at text not null
                );
                create table agent_parents (
                    agent_id text not null, parent_agent_id text not null,
                    primary key (agent_id, parent_agent_id)
                );
                create table agent_sessions (
                    agent_id text not null, seq integer not null,
                    runtime text not null, session_id text not null,
                    workspace text, added_at text not null,
                    primary key (agent_id, seq)
                );
                pragma user_version = 1;",
            )
            .expect("seed v1");
        }

        let store = Store::at(dir.path());
        let agent = store.create_agent("kobo", None, &[]).expect("agent");

        store
            .upsert_cursors(
                &agent.id,
                "agy",
                "uuid-1",
                &[CursorUpdate {
                    source_runtime: Runtime::OpenCode,
                    source_session_id: "ses_1",
                    last_event_id: "e10",
                    last_event_hash: "0123456789abcdef",
                    events_seen: 10,
                }],
            )
            .expect("upsert");

        let map = store
            .load_cursors_for_target(&agent.id, "agy", "uuid-1")
            .expect("load cursors");
        let rec = map
            .get(&(Runtime::OpenCode, "ses_1".to_owned()))
            .expect("rec");
        assert_eq!(rec.last_event_id, "e10");
        assert_eq!(rec.events_seen, 10);

        // Update existing cursor row idempotently.
        store
            .upsert_cursors(
                &agent.id,
                "agy",
                "uuid-1",
                &[CursorUpdate {
                    source_runtime: Runtime::OpenCode,
                    source_session_id: "ses_1",
                    last_event_id: "e15",
                    last_event_hash: "fedcba9876543210",
                    events_seen: 15,
                }],
            )
            .expect("update cursor");
        let map2 = store
            .load_cursors_for_target(&agent.id, "agy", "uuid-1")
            .expect("load updated");
        assert_eq!(
            map2.get(&(Runtime::OpenCode, "ses_1".to_owned()))
                .unwrap()
                .last_event_id,
            "e15"
        );
        assert_eq!(store.dump().unwrap().schema_version, SCHEMA_VERSION);
    }

    fn agent_with(store: &Store, name: &str, hops: &[(Runtime, &str)]) -> AgentDetail {
        let resolved: Vec<(Runtime, String, Option<std::path::PathBuf>)> = hops
            .iter()
            .map(|(runtime, session)| (*runtime, (*session).to_owned(), None))
            .collect();
        store
            .create_agent(name, None, &resolved)
            .expect("create agent")
    }

    #[test]
    fn merge_agents_unions_timelines_keeps_sources_and_carries_cursors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let a = agent_with(
            &store,
            "a",
            &[(Runtime::OpenCode, "ses_a"), (Runtime::Agy, "agy_1")],
        );
        agent_with(
            &store,
            "b",
            &[(Runtime::Agy, "agy_1"), (Runtime::Agy, "agy_2")],
        );

        store
            .upsert_cursors(
                &a.id,
                "opencode",
                "ses_a",
                &[CursorUpdate {
                    source_runtime: Runtime::Agy,
                    source_session_id: "agy_1",
                    last_event_id: "e9",
                    last_event_hash: "hash",
                    events_seen: 9,
                }],
            )
            .expect("cursor");

        let merged = store
            .merge_agents(&["a".to_owned(), "b".to_owned()], "c")
            .expect("merge");

        assert_eq!(merged.name, "c");
        assert_eq!(merged.parent_ids.len(), 2);
        assert_eq!(
            merged
                .hops
                .iter()
                .map(|h| h.session_id.as_str())
                .collect::<Vec<_>>(),
            ["ses_a", "agy_1", "agy_2"]
        );
        assert!(merged.cursors.iter().any(|c| c.target_session_id == "ses_a"
            && c.source_session_id == "agy_1"
            && c.last_event_id == "e9"));
        // Sources are untouched.
        assert!(store.show_agent("a").is_ok());
        assert!(store.show_agent("b").is_ok());
        // A duplicate source is rejected.
        assert!(
            store
                .merge_agents(&["a".to_owned(), "a".to_owned()], "d")
                .is_err()
        );
    }

    #[test]
    fn rebase_absorbs_into_parent_or_forks_the_child() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let parent = agent_with(&store, "parent", &[(Runtime::OpenCode, "ses_p")]);
        agent_with(&store, "child", &[(Runtime::Agy, "agy_c")]);

        let forked = store.rebase_agent("child", "parent", true).expect("fork");
        assert_eq!(forked.name, "child");
        assert_eq!(
            forked
                .hops
                .iter()
                .map(|h| h.session_id.as_str())
                .collect::<Vec<_>>(),
            ["ses_p", "agy_c"]
        );
        assert_eq!(forked.parent_ids, vec![parent.id.clone()]);
        assert!(store.show_agent("parent").is_ok());

        let absorbed = store
            .rebase_agent("child", "parent", false)
            .expect("absorb");
        assert_eq!(absorbed.name, "parent");
        assert!(store.show_agent("child").is_err());
        assert_eq!(
            absorbed
                .hops
                .iter()
                .map(|h| h.session_id.as_str())
                .collect::<Vec<_>>(),
            ["ses_p", "agy_c"]
        );
    }

    #[test]
    fn deliveries_are_recorded_listed_and_prefix_resolved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let agent = store.create_agent("a", None, &[]).expect("agent");
        let hops = vec![DeliveryHop {
            source_runtime: Runtime::Agy,
            source_session_id: "agy_1".to_owned(),
            skipped_events: 2,
            delivered_events: 3,
            total_events: 5,
            cursor_reset: false,
        }];

        let record = store
            .record_delivery(
                &agent.id,
                "opencode",
                "ses_t",
                &hops,
                3,
                "hf_0123456789abcdef",
                "hf_0123456789abcdef.md",
            )
            .expect("record");
        assert_eq!(record.agent_name, "a");
        assert_eq!(record.hops.len(), 1);

        let listed = store.list_deliveries(Some(&agent.id)).expect("list");
        assert_eq!(listed.len(), 1);

        let found = store
            .find_delivery(Some(&agent.id), "hf_0123")
            .expect("find")
            .expect("some");
        assert_eq!(found.artifact_id, "hf_0123456789abcdef");
        assert!(
            store
                .find_delivery(Some(&agent.id), "hf_ffff")
                .expect("find")
                .is_none()
        );
    }
}
