//! Garbage collection of native sessions: plan, confirm, snapshot, delete.
//!
//! Two promises shape this module:
//!
//! - Nothing is deleted before a full-fidelity snapshot of it is stored, so the
//!   reduced transcript survives the native session.
//! - Nothing is deleted by default. `plan` is read-only; `apply` runs only after
//!   an explicit confirmation, and only on leaves: deleting a parent cascades
//!   into its children, and arferry must snapshot everything it deletes.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde::Serialize;

use crate::adapters::{agy, opencode};
use crate::ledger;
use crate::model::{Runtime, Session, SnapshotRecord, Source};
use crate::snapshot;
use crate::transcript::{self, ReduceOptions};

#[derive(Debug, Default)]
pub struct Options {
    pub runtime: Option<Runtime>,
    pub unlinked: bool,
    pub archived: bool,
    pub include_active: bool,
    pub duplicates: bool,
}

#[derive(Debug, Serialize)]
pub struct Candidate {
    pub session: Session,
    pub owners: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotRecord>,
    pub reason: &'static str,
}

#[derive(Debug, Default, Serialize)]
pub struct Plan {
    pub candidates: Vec<Candidate>,
    pub skipped_with_children: usize,
}

/// Lists what could be deleted. Read-only: never touches native stores or the ledger.
pub fn plan(options: &Options) -> Result<Plan> {
    let ledger = ledger::Store::from_env()?;
    let owners = ledger.session_owners()?;
    let snapshots: HashMap<(Runtime, String), SnapshotRecord> = ledger
        .list_snapshots()?
        .into_iter()
        .map(|record| ((record.runtime, record.session_id.clone()), record))
        .collect();

    let mut sessions = Vec::new();
    if options.runtime.is_none() || options.runtime == Some(Runtime::Agy) {
        sessions.extend(agy::Store::from_env()?.list()?);
    }
    if options.runtime.is_none() || options.runtime == Some(Runtime::OpenCode) {
        sessions.extend(opencode::Store::from_env()?.list_including_archived()?);
    }

    let parents: HashSet<(Runtime, String)> = sessions
        .iter()
        .filter_map(|session| {
            session
                .parent
                .clone()
                .map(|parent| (session.runtime, parent))
        })
        .collect();

    // Aborted retries are dead weight even when no agent owns them.
    let mut suggested: HashSet<(Runtime, String)> = HashSet::new();
    if options.duplicates {
        let suggestions = crate::hygiene::detect(&sessions, |runtime, id| {
            digest(runtime, id, ReduceOptions::default())
        })?;
        for suggestion in &suggestions {
            for id in &suggestion.aborted {
                suggested.insert((suggestion.runtime, id.clone()));
            }
        }
    }

    let mut plan = Plan::default();
    for session in sessions {
        if session.archived && !options.archived {
            continue;
        }
        if parents.contains(&(session.runtime, session.id.clone())) {
            plan.skipped_with_children += 1;
            continue;
        }
        if suggested.contains(&(session.runtime, session.id.clone())) {
            let owned = owners
                .get(&(session.runtime, session.id.clone()))
                .cloned()
                .unwrap_or_default();
            let snapshot = snapshots
                .get(&(session.runtime, session.id.clone()))
                .cloned();
            plan.candidates.push(Candidate {
                session,
                owners: owned,
                snapshot,
                reason: "aborted retry",
            });
            continue;
        }
        let owned = owners
            .get(&(session.runtime, session.id.clone()))
            .cloned()
            .unwrap_or_default();
        let snapshot = snapshots
            .get(&(session.runtime, session.id.clone()))
            .cloned();
        let reason = if !owned.is_empty() {
            match (&snapshot, options.include_active) {
                (Some(_), _) => Some("snapshotted"),
                (None, true) => Some("active (--include-active)"),
                (None, false) => None,
            }
        } else if options.unlinked {
            Some("unlinked (--unlinked)")
        } else {
            None
        };
        if let Some(reason) = reason {
            plan.candidates.push(Candidate {
                session,
                owners: owned,
                snapshot,
                reason,
            });
        }
    }
    plan.candidates
        .sort_by_key(|candidate| std::cmp::Reverse(candidate.session.updated_at));
    Ok(plan)
}

#[derive(Debug, Default)]
pub struct Report {
    pub deleted: Vec<(Runtime, String)>,
    pub warnings: Vec<String>,
}

/// Snapshots then deletes each candidate. A snapshot failure aborts before any
/// deletion for that session; earlier sessions in the list may already be gone.
pub fn apply(candidates: &[Candidate]) -> Result<Report> {
    let ledger = ledger::Store::from_env()?;
    let snapshots = snapshot::Store::from_env()?;
    let mut report = Report::default();

    for candidate in candidates {
        let session = &candidate.session;

        let digest = digest_full(session.runtime, &session.id)?;
        let file = snapshots.write(&digest)?;
        ledger.upsert_snapshot(&digest, &file)?;

        match session.runtime {
            Runtime::OpenCode => opencode::delete_session(&session.id)?,
            Runtime::Agy => {
                let agy_report = agy::Store::from_env()?.delete_conversation(&session.id)?;
                report.warnings.extend(agy_report.warnings);
            }
        }
        report.deleted.push((session.runtime, session.id.clone()));
    }
    Ok(report)
}

fn digest(runtime: Runtime, id: &str, options: ReduceOptions) -> Result<transcript::Digest> {
    match runtime {
        Runtime::OpenCode => opencode::Store::from_env()?.digest(id, options),
        Runtime::Agy => agy::Store::from_env()?.digest(id, options),
    }
}

/// Digest without display truncation: this may become the only copy.
fn digest_full(runtime: Runtime, id: &str) -> Result<transcript::Digest> {
    digest(runtime, id, ReduceOptions::snapshot())
}
