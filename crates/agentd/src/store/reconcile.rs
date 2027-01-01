//! A bounded maintenance transaction. Routing state moves; history tables do not.
use super::*;
use agentdocker_core::identity::{AgentAlias, repair_pair};
use agentdocker_core::{
    Channel, Checkpoint, Contest, HandoffBundle, HeldMessage, ReadMark, ReleaseRequest, Validation,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const ROW_LIMIT: usize = 50_000;
const INPUT_BYTES: usize = 64 * 1024 * 1024;
const ARCHIVE_BYTES: usize = 16 * 1024 * 1024;
/// What one record's queue may hold after a session's lives are folded:
/// the offline repair's admission capacity.
const RESUME_QUEUE_MESSAGES: usize = 1000;
const RESUME_QUEUE_BYTES: usize = 4 * 1024 * 1024;
/// The stored observations one fold reads at most: this, or
/// [`RESUME_READ_BYTES_PER_MARK`] for each observation of the read-set
/// capacity when that is more. A stored observation is a few hundred bytes.
const RESUME_READ_BYTES: usize = 4 * 1024 * 1024;
const RESUME_READ_BYTES_PER_MARK: usize = 4 * 1024;

#[cfg(test)]
#[path = "reconcile_tests.rs"]
mod tests;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepairPreview {
    pub canonical: AgentId,
    pub retired: AgentId,
    pub plan_sha256: String,
    pub moved: BTreeMap<String, usize>,
    pub applied: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Document {
    kind: String,
    id: String,
    value: Value,
}

/// A session come back, planned: see [`Store::plan_fold`].
#[derive(Debug)]
pub(crate) struct ResumePlan {
    pub canonical: AgentRecord,
    pub retired: Vec<AgentId>,
    retired_names: BTreeMap<AgentId, String>,
    /// Every alias the store holds, with those that pointed at a retired
    /// record pointed at the canonical one.
    pub aliases: Vec<AgentAlias>,
    /// The documents that named a retired id, rewritten.
    documents: Vec<Document>,
    remove_reads: Vec<String>,
    duplicate_inbox_rows: Vec<i64>,
    /// The one queue, as the store will hold it: durable `seq` order,
    /// each message once. Memory takes this, not an order of its own,
    /// so a reopen delivers the same way.
    pub queue: Vec<Envelope>,
}

pub(crate) struct RepairPlan {
    pub preview: RepairPreview,
    pub records: Vec<AgentRecord>,
    canonical: AgentRecord,
    aliases: Vec<AgentAlias>,
    leases: Vec<Lease>,
    documents: Vec<Document>,
    remove_documents: Vec<(String, String)>,
    duplicate_inbox_rows: Vec<i64>,
    cursors: BTreeMap<String, i64>,
    before: Value,
}

impl Store {
    pub(crate) fn identity_aliases(&self) -> Result<Vec<AgentAlias>> {
        let mut statement = self
            .conn
            .prepare("SELECT id,json FROM documents WHERE kind='identity_alias' ORDER BY id")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (id, raw) = row?;
            let alias: AgentAlias = serde_json::from_str(&raw)?;
            anyhow::ensure!(
                id == alias.retired.as_str(),
                "identity alias key disagrees with its retired ID"
            );
            Ok(alias)
        })
        .collect()
    }

    fn check_repair_size(&self) -> Result<()> {
        let mut total_bytes = 0i64;
        for table in ["agents", "leases", "inbox", "documents"] {
            let (rows, bytes): (i64, i64) = self.conn.query_row(
                &format!(
                    "SELECT COUNT(*), COALESCE(SUM(length(CAST(json AS BLOB))),0) FROM {table}"
                ),
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            total_bytes = total_bytes.saturating_add(bytes);
            anyhow::ensure!(
                rows <= ROW_LIMIT as i64 && total_bytes <= INPUT_BYTES as i64,
                "state exceeds bounded identity-repair inspection capacity"
            );
        }
        let cursor_bytes: i64 = self.conn.query_row("SELECT COALESCE(SUM(length(agent)+length(project)+length(updated_at)+8),0) FROM journal_cursors", [], |row|row.get(0))?;
        let cursor_rows: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM journal_cursors", [], |row| row.get(0))?;
        anyhow::ensure!(
            cursor_rows <= ROW_LIMIT as i64
                && total_bytes.saturating_add(cursor_bytes) <= INPUT_BYTES as i64,
            "journal cursors exceed bounded identity-repair inspection capacity"
        );
        Ok(())
    }

    pub(crate) fn repair(
        &self,
        kept: &AgentId,
        retired: &AgentId,
        expected: Option<&str>,
        now: DateTime<Utc>,
        quiescent: impl Fn(&[AgentRecord]) -> Result<()>,
    ) -> Result<RepairPreview> {
        // A preview opens the database read-only, where a write transaction
        // cannot begin; apply opens it exclusively and takes the write lock
        // as it begins, like every other write.
        let tx = if self.conn.is_readonly(rusqlite::MAIN_DB)? {
            self.conn.unchecked_transaction()?
        } else {
            write_transaction(&self.conn)?
        };
        self.check_repair_size()?;
        // The JSON describes the identity evidence, while writes address SQL
        // keys. Refuse disagreement before either one can authorize a move of
        // a different stored record. This also applies to receipt replay.
        for (table, mismatch) in [
            (
                "agents",
                "id IS NOT json_extract(json,'$.id') OR name IS NOT json_extract(json,'$.spec.name')",
            ),
            (
                "leases",
                "id IS NOT json_extract(json,'$.id') OR holder IS NOT json_extract(json,'$.holder') OR resource IS NOT json_extract(json,'$.resource')",
            ),
        ] {
            let inconsistent: bool = self.conn.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {mismatch})"),
                [],
                |row| row.get(0),
            )?;
            anyhow::ensure!(
                !inconsistent,
                "{table} keys disagree with stored identity evidence; repair refused"
            );
        }
        if let Some(alias) = self.document::<AgentAlias>("identity_alias", retired.as_str())? {
            anyhow::ensure!(
                &alias.canonical == kept,
                "former ID already resolves to a different canonical record"
            );
            let archive = self
                .document::<Value>("identity_reconciliation", retired.as_str())?
                .context("identity archive is missing")?;
            let mut preview: RepairPreview = serde_json::from_value(archive["plan"].clone())?;
            anyhow::ensure!(
                archive["format"] == 1 && preview.canonical == *kept && preview.retired == *retired,
                "the original repair archive does not describe this pair; inspect the current canonical identity"
            );
            if let Some(expected) = expected {
                anyhow::ensure!(
                    preview.plan_sha256 == expected,
                    "repair plan has changed; inspect again"
                );
            }
            preview.applied = true;
            tx.rollback()?;
            return Ok(preview);
        }
        let plan = self.plan_repair(kept, retired)?;
        let mut preview = plan.preview.clone();
        if let Some(expected) = expected {
            anyhow::ensure!(
                expected == preview.plan_sha256,
                "repair plan has changed; inspect again"
            );
            quiescent(&plan.records)?;
            self.write_repair(&plan, now)?;
            tx.commit()?;
            preview.applied = true;
        } else {
            tx.rollback()?;
        }
        Ok(preview)
    }
    /// Inspection never initializes or upgrades state. Exclusive locking mode
    /// is selected before the first database read for apply. In WAL mode this
    /// refuses even an idle existing connection, independently of socket names.
    pub(crate) fn open_repair(path: &Path, exclusive: bool) -> Result<Self> {
        crate::initialize_storage_platform()?;
        agentdocker_host::dirs::read_private_file(path)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut companion = path.as_os_str().to_owned();
            companion.push(suffix);
            let companion = PathBuf::from(companion);
            match std::fs::symlink_metadata(&companion) {
                Ok(_) => {
                    agentdocker_host::dirs::read_private_file(&companion)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        let flags = if exclusive {
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(std::time::Duration::ZERO)?;
        if exclusive {
            // In WAL mode this must be the first statement. rusqlite's
            // pragma_update first queries pragma_pragma_list, which would
            // open the database in shared mode before taking the lock.
            let locking: String =
                conn.query_row("PRAGMA locking_mode=EXCLUSIVE", [], |row| row.get(0))?;
            anyhow::ensure!(
                locking.eq_ignore_ascii_case("exclusive"),
                "exclusive locking unavailable"
            );
        }
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .context(
                "state is still open elsewhere; stop its daemon before applying identity repair",
            )?;
        anyhow::ensure!(
            mode.eq_ignore_ascii_case("wal"),
            "identity repair requires existing WAL state"
        );
        let schema: String = conn.query_row(
            "SELECT value FROM meta WHERE key='schema_version'",
            [],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            schema
                .parse::<i64>()
                .is_ok_and(|n| (10..=SCHEMA_VERSION).contains(&n)),
            "identity repair requires schema 10 through {SCHEMA_VERSION}; found {schema}"
        );
        Ok(Self {
            conn,
            fts: false,
            pending_from: std::cell::Cell::new(None),
            messages_fts: std::cell::Cell::new(false),
            read_capacity: std::cell::Cell::new(agentdocker_core::config::READ_SET_CAPACITY),
            #[cfg(test)]
            evidence_stages: std::cell::Cell::new(None),
            #[cfg(test)]
            receipt_cap: std::cell::Cell::new(None),
        })
    }

    /// Must run inside the caller's snapshot/maintenance transaction.
    pub(crate) fn plan_repair(&self, kept: &AgentId, retired: &AgentId) -> Result<RepairPlan> {
        let mut records = self.load_agents()?;
        records.sort_by(|a, b| a.id.cmp(&b.id));
        repair_pair(&records, kept, retired).map_err(anyhow::Error::msg)?;
        let old_record = records
            .iter()
            .find(|r| &r.id == retired)
            .expect("validated");
        let mut canonical = records
            .iter()
            .find(|r| &r.id == kept)
            .expect("validated")
            .clone();
        for (key, value) in &old_record.spec.labels {
            if canonical
                .spec
                .labels
                .get(key)
                .is_none_or(|current| current.is_empty())
            {
                canonical.spec.labels.insert(key.clone(), value.clone());
            }
        }
        canonical.last_seen = canonical.last_seen.max(old_record.last_seen);
        let mut moved = BTreeMap::new();
        let mut all_leases = self.load_leases()?;
        all_leases.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
        let leases: Vec<_> = all_leases
            .iter()
            .filter(|l| &l.holder == retired)
            .cloned()
            .map(|mut l| {
                l.holder = kept.clone();
                l
            })
            .collect();
        for old in &leases {
            anyhow::ensure!(
                !all_leases
                    .iter()
                    .any(|l| &l.holder == kept && l.resource.overlaps(&old.resource)),
                "the identities hold overlapping leases; resolve their ownership before repair"
            );
        }
        moved.insert("leases".into(), leases.len());
        let mut stmt = self.conn.prepare(
            "SELECT seq, agent, message_id, json FROM inbox WHERE agent IN (?1, ?2) ORDER BY seq",
        )?;
        let inbox: Vec<(i64, String, String, String)> = stmt
            .query_map(params![kept.as_str(), retired.as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut seen = BTreeMap::new();
        let mut bytes = 0usize;
        let mut duplicate_inbox_rows = Vec::new();
        for (seq, _, id, raw) in &inbox {
            let envelope: Envelope = serde_json::from_str(raw)?;
            anyhow::ensure!(
                envelope.id.as_str() == id,
                "stored inbox message ID disagrees with its envelope"
            );
            if let Some(previous) = seen.get(id) {
                anyhow::ensure!(
                    previous == &envelope,
                    "duplicate message ID carries different content"
                );
                duplicate_inbox_rows.push(*seq);
            } else {
                bytes = bytes.saturating_add(serde_json::to_vec(&envelope)?.len());
                seen.insert(id.clone(), envelope);
            }
        }
        anyhow::ensure!(
            seen.len() <= 1000 && bytes <= 4 * 1024 * 1024,
            "combined inbox exceeds admission capacity; acknowledge messages before repair"
        );
        moved.insert(
            "inbox".into(),
            inbox
                .iter()
                .filter(|(_, agent, _, _)| agent == retired.as_str())
                .count(),
        );
        moved.insert("duplicate_inbox_copies".into(), duplicate_inbox_rows.len());
        let mut stmt = self
            .conn
            .prepare("SELECT kind,id,json FROM documents ORDER BY kind,id")?;
        let raw_docs: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut docs = Vec::new();
        for (kind, id, raw) in &raw_docs {
            docs.push(Document {
                kind: kind.clone(),
                id: id.clone(),
                value: serde_json::from_str(raw)?,
            });
        }
        let mut aliases = self.identity_aliases()?;
        let mut registry = agentdocker_core::Registry::new();
        for r in &records {
            registry.insert(r.clone())?;
        }
        registry.restore_aliases(&aliases)?;
        for alias in &mut aliases {
            if &alias.canonical == retired {
                alias.canonical = kept.clone();
            }
        }
        let mut documents = Vec::new();
        let mut old_documents = Vec::new();
        let mut remove_documents = Vec::new();
        for doc in &docs {
            if doc.kind == "identity_alias" && doc.value["canonical"] == retired.as_str() {
                old_documents.push(doc.clone());
            }
            if doc.kind == "reads" && (doc.id == retired.as_str() || doc.id == kept.as_str()) {
                continue;
            }
            let value = rewrite_document(doc, kept, retired)?;
            if value != doc.value {
                *moved.entry(doc.kind.clone()).or_insert(0) += 1;
                old_documents.push(doc.clone());
                documents.push(Document {
                    value,
                    ..doc.clone()
                });
            }
        }
        let read_docs: Vec<_> = docs
            .iter()
            .filter(|d| d.kind == "reads" && (d.id == kept.as_str() || d.id == retired.as_str()))
            .collect();
        if read_docs.iter().any(|d| d.id == retired.as_str()) {
            let mut reads = BTreeMap::<PathBuf, ReadMark>::new();
            for doc in read_docs {
                old_documents.push(doc.clone());
                for mark in serde_json::from_value::<Vec<ReadMark>>(doc.value.clone())? {
                    if let Some(before) = reads.get(&mark.path) {
                        anyhow::ensure!(
                            before.version == mark.version && before.head == mark.head,
                            "read sets disagree about the same physical path"
                        );
                        if before.at > mark.at {
                            continue;
                        }
                    }
                    reads.insert(mark.path.clone(), mark);
                }
            }
            anyhow::ensure!(
                reads.len() <= self.read_capacity(),
                "combined read set exceeds the read-set capacity of {}",
                self.read_capacity()
            );
            moved.insert("reads".into(), reads.len());
            documents.push(Document {
                kind: "reads".into(),
                id: kept.to_string(),
                value: serde_json::to_value(reads.into_values().collect::<Vec<_>>())?,
            });
            remove_documents.push(("reads".into(), retired.to_string()));
        }
        let mut stmt=self.conn.prepare("SELECT agent,project,seq,updated_at FROM journal_cursors WHERE agent IN (?1,?2) ORDER BY agent,project")?;
        let old_cursors: Vec<(String, String, i64, String)> = stmt
            .query_map(params![kept.as_str(), retired.as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut cursor_pairs = BTreeMap::<String, (Option<i64>, Option<i64>)>::new();
        for (agent, project, seq, _) in &old_cursors {
            anyhow::ensure!(*seq >= 0, "negative journal cursor");
            let pair = cursor_pairs.entry(project.clone()).or_default();
            if agent == kept.as_str() {
                pair.0 = Some(*seq)
            } else {
                pair.1 = Some(*seq)
            }
        }
        // The least-read cursor preserves unread history. MAX would silently
        // mark one identity's unread work as already consumed by the other.
        let cursors = cursor_pairs
            .into_iter()
            .map(|(project, (a, b))| (project, a.unwrap_or(0).min(b.unwrap_or(0))))
            .collect::<BTreeMap<_, _>>();
        moved.insert("journal_cursors".into(), cursors.len());
        let before = serde_json::json!({"canonical":records.iter().find(|r| &r.id==kept),"retired":old_record,"documents":old_documents,"leases":all_leases.iter().filter(|l| &l.holder==retired).collect::<Vec<_>>(),"inbox":inbox,"cursors":old_cursors});
        anyhow::ensure!(
            serde_json::to_vec(&before)?.len() <= ARCHIVE_BYTES,
            "repair before-images exceed archive capacity"
        );
        let fingerprint = serde_json::to_vec(
            &serde_json::json!({"format":1,"schema":SCHEMA_VERSION,"effects":{"canonical":canonical,"aliases":aliases,"leases":leases,"documents":documents,"remove_documents":remove_documents,"duplicate_inbox_rows":duplicate_inbox_rows,"cursors":cursors},"records":records,"leases":all_leases,"documents":raw_docs,"inbox":inbox,"cursors":old_cursors,"event_seq":self.max_event_seq()?,"canonical":kept,"retired":retired}),
        )?;
        let preview = RepairPreview {
            canonical: kept.clone(),
            retired: retired.clone(),
            plan_sha256: format!("{:x}", Sha256::digest(fingerprint)),
            moved,
            applied: false,
        };
        Ok(RepairPlan {
            preview,
            records,
            canonical,
            aliases,
            leases,
            documents,
            remove_documents,
            duplicate_inbox_rows,
            cursors,
            before,
        })
    }

    /// The plan for retiring records into one: a session come back, every
    /// life it left — the fresh record and any earlier ended one — into the
    /// record that ended last. What the offline repair does for one pair, on
    /// the live connection for several: the queued rows of all of them
    /// become one queue in durable `seq` order with each message once (the same
    /// broadcast reached more than one life; a duplicate that differs in
    /// content refuses the fold),
    /// every active routing document that names a retired id is rewritten
    /// to the canonical one under the same refusals (an access grant, a
    /// restore point, a review, question, handoff, release request or held
    /// message that would become its own), while immutable history, catalog,
    /// content and operational documents stay byte-for-byte unchanged and
    /// resolve former ids through `identity_alias` (unknown kinds still fail
    /// closed), an alias that pointed at a retired record is pointed at the
    /// canonical one,
    /// and the retired records' cursors go. A retired record that holds a
    /// lease is refused here too. Observations join by physical path,
    /// retaining the latest capture; conflicting captures at the same
    /// time refuse the entire fold. Nothing is written.
    pub(crate) fn plan_fold(
        &self,
        canonical: &AgentRecord,
        retired: &[AgentId],
    ) -> Result<ResumePlan> {
        let kept = &canonical.id;
        anyhow::ensure!(!retired.is_empty(), "nothing to fold");
        anyhow::ensure!(
            !retired.contains(kept),
            "the canonical record cannot be retired into itself"
        );
        // Bounded like the offline repair: this runs under the state
        // lock at registration, so a store too large to scan, or queues
        // that together exceed what one record may hold, refuse rather
        // than stall the daemon or overfill the queue.
        self.check_repair_size()?;
        let retired_names: BTreeMap<_, _> = self
            .load_agents()?
            .into_iter()
            .filter(|r| retired.contains(&r.id))
            .map(|r| (r.id, r.spec.name))
            .collect();
        anyhow::ensure!(
            retired_names.len() == retired.len(),
            "a retired record is missing or named twice"
        );
        for lease in self.load_leases()? {
            anyhow::ensure!(
                !retired.contains(&lease.holder),
                "a retired record holds a lease; release it before the session is resumed"
            );
        }
        let ids: Vec<&str> = std::iter::once(kept)
            .chain(retired)
            .map(AgentId::as_str)
            .collect();
        let placeholders = vec!["?"; ids.len()].join(",");
        let mut stmt = self.conn.prepare(&format!(
            "SELECT seq, agent, message_id, json FROM inbox WHERE agent IN ({placeholders}) ORDER BY seq"
        ))?;
        let inbox: Vec<(i64, String, String, String)> = stmt
            .query_map(rusqlite::params_from_iter(ids), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut seen = BTreeMap::new();
        let mut duplicate_inbox_rows = Vec::new();
        let mut queue = Vec::new();
        let mut bytes = 0usize;
        for (seq, _, id, raw) in &inbox {
            let envelope: Envelope = serde_json::from_str(raw)?;
            anyhow::ensure!(
                envelope.id.as_str() == id,
                "stored inbox message ID disagrees with its envelope"
            );
            match seen.get(id) {
                Some(previous) => {
                    anyhow::ensure!(
                        previous == &envelope,
                        "duplicate message ID carries different content"
                    );
                    duplicate_inbox_rows.push(*seq);
                }
                None => {
                    bytes = bytes.saturating_add(raw.len());
                    seen.insert(id.clone(), envelope.clone());
                    queue.push(envelope);
                }
            }
        }
        anyhow::ensure!(
            queue.len() <= RESUME_QUEUE_MESSAGES && bytes <= RESUME_QUEUE_BYTES,
            "the combined queue exceeds what one record may hold; acknowledge messages before the session is resumed"
        );
        let mut stmt = self
            .conn
            .prepare("SELECT kind,id,json FROM documents ORDER BY kind,id")?;
        let raw_docs: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut documents = Vec::new();
        let mut remove_reads = Vec::new();
        let mut read_marks = Vec::new();
        let mut read_bytes = 0usize;
        let mut has_read_documents = false;
        let capacity = self.read_capacity();
        let read_budget =
            RESUME_READ_BYTES.max(capacity.saturating_mul(RESUME_READ_BYTES_PER_MARK));
        for (kind, id, raw) in &raw_docs {
            if kind == "reads" && (id == kept.as_str() || retired.iter().any(|r| r.as_str() == id))
            {
                has_read_documents = true;
                read_bytes = read_bytes.saturating_add(raw.len());
                anyhow::ensure!(
                    read_bytes <= read_budget,
                    "combined observations exceed the {read_budget}-byte resumption budget"
                );
                let reads: Vec<ReadMark> = serde_json::from_str(raw)?;
                anyhow::ensure!(
                    reads.len() <= capacity,
                    "a retained observation set exceeds the read-set capacity of {capacity}"
                );
                read_marks.extend(reads);
                if id != kept.as_str() {
                    remove_reads.push(id.clone());
                }
                continue;
            }
            let doc = Document {
                kind: kind.clone(),
                id: id.clone(),
                value: serde_json::from_str(raw)?,
            };
            let mut value = doc.value.clone();
            for old in retired {
                let current = Document {
                    value: value.clone(),
                    ..doc.clone()
                };
                value = rewrite_document(&current, kept, old)?;
            }
            if value != doc.value {
                documents.push(Document { value, ..doc });
            }
        }
        if has_read_documents {
            // Sort every capture before merging so even conflicting older
            // equal-time captures are refused independent of document order.
            read_marks.sort_by(|a, b| a.path.cmp(&b.path).then(a.at.cmp(&b.at)));
            for pair in read_marks.windows(2) {
                let (a, b) = (&pair[0], &pair[1]);
                anyhow::ensure!(
                    a.path != b.path
                        || a.at != b.at
                        || (a.version == b.version && a.head == b.head),
                    "retained observations disagree at the same capture time"
                );
            }
            let reads: BTreeMap<_, _> = read_marks
                .into_iter()
                .map(|mark| (mark.path.clone(), mark))
                .collect();
            anyhow::ensure!(
                reads.len() <= capacity,
                "combined observation set exceeds the read-set capacity of {capacity}"
            );
            documents.push(Document {
                kind: "reads".into(),
                id: kept.to_string(),
                value: serde_json::to_value(reads.into_values().collect::<Vec<_>>())?,
            });
        }
        let mut aliases = self.identity_aliases()?;
        for alias in &mut aliases {
            anyhow::ensure!(
                !retired.contains(&alias.retired) && &alias.retired != kept,
                "a record to fold is already an alias"
            );
            if retired.contains(&alias.canonical) {
                alias.canonical = kept.clone();
            }
        }
        Ok(ResumePlan {
            canonical: canonical.clone(),
            retired: retired.to_vec(),
            retired_names,
            aliases,
            documents,
            duplicate_inbox_rows,
            remove_reads,
            queue,
        })
    }

    /// The cards and roles a retired life held, onto the canonical record
    /// it is folded into: a sample from that life is attributed to the
    /// canonical id through the alias, so its holdings must be found there
    /// too, however late the sample is read. The moved history stays that
    /// life's: a role interval the retired life still held is closed at
    /// the fold, never left open under the canonical id to name the old
    /// role for responses made after it; and a canonical record with no
    /// role history of its own gets its own open interval from its
    /// registration, so that for its own life the moved intervals neither
    /// cover it nor stand as the earliest roles kept. That interval holds
    /// the roles the canonical record is on record with, not what the plan
    /// merges into it: a role inherited from the retired record is a change
    /// the upsert that follows keeps as a transition at the fold, so the
    /// canonical record's life before it stays under the roles it had. A
    /// record not yet on record registers with the plan's. A holding the
    /// canonical record already has under the same key is replaced by the
    /// moved one.
    fn move_usage_holdings(
        &self,
        canonical: &AgentRecord,
        retired: &AgentId,
        now: DateTime<Utc>,
    ) -> Result<()> {
        use super::usage::{HELD_ROLE, text};
        let kept = canonical.id.as_str();
        let own_history: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM usage_holdings WHERE agent=?1 AND kind=?2)",
            params![kept, HELD_ROLE],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "UPDATE usage_holdings SET until=max(since,?3) WHERE agent=?1 AND kind=?2 AND until IS NULL",
            params![retired.as_str(), HELD_ROLE, text(now)],
        )?;
        self.conn.execute(
            "UPDATE OR REPLACE usage_holdings SET agent=?1 WHERE agent=?2",
            params![kept, retired.as_str()],
        )?;
        if !own_history {
            use rusqlite::OptionalExtension;
            let persisted: Option<Option<String>> = self
                .conn
                .query_row(
                    "SELECT json_extract(json,'$.spec.labels.role') FROM agents WHERE id=?1",
                    [kept],
                    |r| r.get(0),
                )
                .optional()?;
            let role = match persisted {
                Some(role) => role.unwrap_or_default(),
                None => canonical
                    .spec
                    .labels
                    .get(agentdocker_core::agent::ROLE_LABEL)
                    .cloned()
                    .unwrap_or_default(),
            };
            self.conn.execute(
                "INSERT OR REPLACE INTO usage_holdings (agent,kind,since,until,value) VALUES (?1,?2,?3,NULL,?4)",
                params![kept, HELD_ROLE, text(canonical.created_at), role],
            )?;
        }
        Ok(())
    }

    /// The plan, written whole: one transaction with the event, so a
    /// failure anywhere leaves the session as it was.
    #[cfg(test)]
    pub(crate) fn write_resume(&self, plan: &ResumePlan, event: &Event) -> Result<()> {
        self.write_resume_events(plan, std::slice::from_ref(event))
    }

    /// The plan, written whole in one transaction with every event in `events`
    /// (for example dead-binding `InputUnbound` events ahead of `SessionResumed`).
    pub(crate) fn write_resume_events(&self, plan: &ResumePlan, events: &[Event]) -> Result<()> {
        let kept = &plan.canonical.id;
        let now = events
            .last()
            .context("resume commit requires at least one event")?
            .at;
        let tx = write_transaction(&self.conn)?;
        for seq in &plan.duplicate_inbox_rows {
            self.conn.execute("DELETE FROM inbox WHERE seq=?1", [seq])?;
        }
        for old in &plan.retired {
            self.conn.execute(
                "UPDATE inbox SET agent=?1 WHERE agent=?2",
                params![kept.as_str(), old.as_str()],
            )?;
            self.move_usage_holdings(&plan.canonical, old, now)?;
            self.conn
                .execute("DELETE FROM journal_cursors WHERE agent=?1", [old.as_str()])?;
            self.merge_topic_cursors(kept, old)?;
            self.conn
                .execute("DELETE FROM agents WHERE id=?1", [old.as_str()])?;
        }
        for doc in &plan.documents {
            self.put_document(&doc.kind, &doc.id, &doc.value)?;
        }
        for id in &plan.remove_reads {
            self.delete_document("reads", id)?;
        }
        self.upsert_agent(&plan.canonical)?;
        for alias in &plan.aliases {
            self.put_document("identity_alias", alias.retired.as_str(), alias)?;
        }
        for old in &plan.retired {
            let alias = AgentAlias {
                retired: old.clone(),
                canonical: kept.clone(),
                retired_name: Some(plan.retired_names[old].clone()),
                reconciled_at: now,
            };
            self.put_document("identity_alias", old.as_str(), &alias)?;
        }
        for event in events {
            self.append_event(event)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Caller owns the exclusive database connection and a single transaction.
    /// Event failure therefore rolls every move, alias and schema change back.
    pub(crate) fn write_repair(&self, plan: &RepairPlan, now: DateTime<Utc>) -> Result<()> {
        let kept = &plan.preview.canonical;
        let retired = &plan.preview.retired;
        for lease in &plan.leases {
            self.upsert_lease(lease)?;
        }
        for seq in &plan.duplicate_inbox_rows {
            self.conn.execute("DELETE FROM inbox WHERE seq=?1", [seq])?;
        }
        self.conn.execute(
            "UPDATE inbox SET agent=?1 WHERE agent=?2",
            params![kept.as_str(), retired.as_str()],
        )?;
        self.move_usage_holdings(&plan.canonical, retired, now)?;
        for doc in &plan.documents {
            self.put_document(&doc.kind, &doc.id, &doc.value)?;
        }
        for (kind, id) in &plan.remove_documents {
            self.delete_document(kind, id)?;
        }
        for (project, seq) in &plan.cursors {
            self.conn.execute("INSERT INTO journal_cursors(agent,project,seq,updated_at) VALUES(?1,?2,?3,?4) ON CONFLICT(agent,project) DO UPDATE SET seq=excluded.seq,updated_at=excluded.updated_at",params![kept.as_str(),project,seq,now.to_rfc3339()])?;
        }
        self.conn.execute(
            "DELETE FROM journal_cursors WHERE agent=?1",
            [retired.as_str()],
        )?;
        self.upsert_agent(&plan.canonical)?;
        self.conn
            .execute("DELETE FROM agents WHERE id=?1", [retired.as_str()])?;
        for alias in &plan.aliases {
            self.put_document("identity_alias", alias.retired.as_str(), alias)?;
        }
        let alias = AgentAlias {
            retired: retired.clone(),
            canonical: kept.clone(),
            retired_name: Some(
                plan.records
                    .iter()
                    .find(|r| r.id == *retired)
                    .context("repair plan lacks retired record")?
                    .spec
                    .name
                    .clone(),
            ),
            reconciled_at: now,
        };
        self.put_document("identity_alias", retired.as_str(), &alias)?;
        self.put_document(
            "identity_reconciliation",
            retired.as_str(),
            &serde_json::json!({"format":1,"alias":alias,"plan":plan.preview,"before":plan.before}),
        )?;
        self.conn.execute(
            "UPDATE meta SET value=?1 WHERE key='schema_version'",
            [SCHEMA_VERSION.to_string()],
        )?;
        let mut event = Event::new(
            agentdocker_core::EventKind::AgentReconciled {
                canonical: kept.clone(),
                retired: retired.clone(),
                plan_sha256: plan.preview.plan_sha256.clone(),
            },
            now,
        );
        event.seq = self
            .max_event_seq()?
            .checked_add(1)
            .context("event sequence exhausted")?;
        self.append_event(&event)?;
        Ok(())
    }
}

fn replace(id: &mut AgentId, kept: &AgentId, old: &AgentId) {
    if id == old {
        *id = kept.clone();
    }
}
fn optional(id: &mut Option<AgentId>, kept: &AgentId, old: &AgentId) {
    if let Some(id) = id {
        replace(id, kept, old);
    }
}
fn unique(ids: &mut Vec<AgentId>) {
    let mut seen = BTreeSet::new();
    ids.retain(|id| seen.insert(id.clone()));
}
fn contains(value: &Value, id: &AgentId) -> bool {
    match value {
        Value::String(s) => s == id.as_str(),
        Value::Array(a) => a.iter().any(|v| contains(v, id)),
        Value::Object(o) => o.values().any(|v| contains(v, id)),
        _ => false,
    }
}

fn rewrite_document(doc: &Document, kept: &AgentId, old: &AgentId) -> Result<Value> {
    if doc.kind == "access"
        && (doc.value.get("agent") == Some(&Value::String(kept.to_string()))
            || doc.value.get("agent") == Some(&Value::String(old.to_string())))
    {
        anyhow::bail!("scoped access grants must be resolved before identity repair");
    }
    // Historical archives are deliberately immutable. Current aliases are
    // retargeted as typed records by write_repair, never by recursive text edits.
    if matches!(
        doc.kind.as_str(),
        "identity_reconciliation" | "identity_alias"
    ) {
        return Ok(doc.value.clone());
    }
    // An owner still to be let go is named by the address it serves at,
    // which is the id it was started under: retargeting it would point at
    // files that do not exist.
    if doc.kind == super::UNACKNOWLEDGED_EXIT {
        return Ok(doc.value.clone());
    }
    if doc.kind == "restore_point" && (doc.id == old.as_str() || doc.id == kept.as_str()) {
        anyhow::bail!("restore intent must be resolved before identity repair");
    }
    if doc.id != old.as_str() && !contains(&doc.value, old) {
        return Ok(doc.value.clone());
    }
    Ok(match doc.kind.as_str() {
        "channel" => {
            let mut c: Channel = serde_json::from_value(doc.value.clone())?;
            for id in &mut c.members {
                replace(id, kept, old);
            }
            unique(&mut c.members);
            optional(&mut c.opened_by, kept, old);
            for review in &mut c.reviews {
                let distinct = review.by != review.of;
                replace(&mut review.by, kept, old);
                replace(&mut review.of, kept, old);
                anyhow::ensure!(
                    !distinct || review.by != review.of,
                    "repair would turn an existing review into a self-review"
                );
            }
            serde_json::to_value(c)?
        }
        "task" => {
            // A card remains the same work after its provider session resumes.
            // Migrate only typed identity fields; the title, acceptance text,
            // column and timestamps are not identity references. This does not
            // grant or renew a lease: the normal resume and pull guards apply.
            let mut task: agentdocker_core::Task = serde_json::from_value(doc.value.clone())?;
            task.repair_identity(old, kept);
            serde_json::to_value(task)?
        }
        "question" => {
            let mut q: agentdocker_core::Question = serde_json::from_value(doc.value.clone())?;
            let was_self =
                matches!(&q.to,agentdocker_core::Destination::Agent(to) if to.as_str()==q.from);
            if q.from == old.as_str() {
                q.from = kept.to_string();
            }
            if let agentdocker_core::Destination::Agent(to) = &mut q.to {
                replace(to, kept, old);
            }
            let is_self =
                matches!(&q.to,agentdocker_core::Destination::Agent(to) if to.as_str()==q.from);
            anyhow::ensure!(
                was_self || !is_self,
                "repair would turn a pending question into a self-question"
            );
            serde_json::to_value(q)?
        }
        "checkpoint" => {
            let mut c: Checkpoint = serde_json::from_value(doc.value.clone())?;
            replace(&mut c.from, kept, old);
            optional(&mut c.accepted_by, kept, old);
            serde_json::to_value(c)?
        }
        "validation" => {
            let mut v: Validation = serde_json::from_value(doc.value.clone())?;
            replace(&mut v.agent, kept, old);
            if let Some(c) = &mut v.container {
                anyhow::ensure!(
                    &c.agent != old,
                    "container validation identity requires a separate transfer"
                );
            }
            serde_json::to_value(v)?
        }
        "handoff" => {
            let mut h: HandoffBundle = serde_json::from_value(doc.value.clone())?;
            let distinct = h.to.as_ref().is_some_and(|to| to != &h.from);
            replace(&mut h.from, kept, old);
            optional(&mut h.to, kept, old);
            anyhow::ensure!(
                !distinct || h.to.as_ref() != Some(&h.from),
                "repair would turn a handoff into a self-handoff"
            );
            for l in &mut h.leases {
                replace(&mut l.holder, kept, old);
            }
            serde_json::to_value(h)?
        }
        "contest" => {
            let mut c: Contest = serde_json::from_value(doc.value.clone())?;
            if c.opened_by == old.as_str() {
                c.opened_by = kept.to_string();
            }
            for id in &mut c.entrants {
                replace(id, kept, old);
            }
            unique(&mut c.entrants);
            let mut entries = BTreeSet::new();
            for entry in &mut c.entries {
                replace(&mut entry.agent, kept, old);
                anyhow::ensure!(
                    entries.insert(entry.agent.clone()),
                    "both identities have contest entries; resolve the contest before repair"
                );
            }
            optional(&mut c.winner, kept, old);
            serde_json::to_value(c)?
        }
        "release_request" => {
            let mut r: ReleaseRequest = serde_json::from_value(doc.value.clone())?;
            let distinct = r.requester != r.holder;
            replace(&mut r.requester, kept, old);
            replace(&mut r.holder, kept, old);
            anyhow::ensure!(
                !distinct || r.requester != r.holder,
                "repair would turn a release request into a self-request"
            );
            serde_json::to_value(r)?
        }
        "held_message" => {
            let mut h: HeldMessage = serde_json::from_value(doc.value.clone())?;
            let was_self = matches!(
                &h.envelope.to,
                agentdocker_core::Destination::Agent(to) if to.as_str() == h.envelope.from
            );
            if h.envelope.from == old.as_str() {
                h.envelope.from = kept.to_string();
            }
            if let agentdocker_core::Destination::Agent(to) = &mut h.envelope.to {
                replace(to, kept, old);
            }
            let is_self = matches!(
                &h.envelope.to,
                agentdocker_core::Destination::Agent(to) if to.as_str() == h.envelope.from
            );
            anyhow::ensure!(
                was_self || !is_self,
                "repair would turn a held message into a self-message"
            );
            serde_json::to_value(h)?
        }
        // Immutable history, catalog, content and operational documents stay
        // byte-for-byte as originally written; `identity_alias` is
        // authoritative when readers compare or look up former agent IDs.
        "task_comment" | "task_entry" | "plan" | "project_file" | "file_body" | "file_link"
        | "memory" | "memory_retirement" | "memory_mirror" | "code_verdict" | "gate_run"
        | "board" | "tag" | "crew" | "role" | "board_rule" | "pause" | "image_build" | "usage" => {
            doc.value.clone()
        }
        "reads" => doc.value.clone(),
        _ => anyhow::bail!(
            "document kind {} contains the retired identity and requires explicit migration support",
            doc.kind
        ),
    })
}
