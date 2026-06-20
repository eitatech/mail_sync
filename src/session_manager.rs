use std::collections::{HashMap, HashSet};
use std::thread;
use std::time::{Duration, Instant};

use comfy_table::{Attribute, Cell, Color, ColumnConstraint, ContentArrangement, Table, Width};
use comfy_table::modifiers::UTF8_ROUND_CORNERS;
use comfy_table::presets::UTF8_FULL;
use indicatif::{HumanDuration, MultiProgress, ProgressBar, ProgressStyle};
use imap::{types::Fetch, ClientBuilder, Session};
use imap_proto::NameAttribute;
use utf7_imap::{decode_utf7_imap, encode_utf7_imap};

use crate::store::{EmailStore, FetchedMsg, MailboxInfo, MailFlag};

/// Decode a mailbox name from IMAP UTF-7 to UTF-8 for display/storage.
fn decode_mailbox_name(name: &str) -> String {
    decode_utf7_imap(name.to_string())
}

/// Encode a mailbox name from UTF-8 to IMAP UTF-7 for sending to the server.
fn encode_mailbox_name(name: &str) -> String {
    encode_utf7_imap(name.to_string())
}

const HEADER_BATCH_SIZE: usize = 1000;
const BODY_BATCH_SIZE: usize = 50;
const MAX_RETRIES: u32 = 3;
const RETRY_BASE_DELAY_MS: u64 = 1000;

// ═════════════════════════════════════════════════════════════════════════════
// Creds & ImapStore
// ═════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone)]
struct Creds {
    host: String,
    user: String,
    password: String,
    insecure: bool,
}

pub struct ImapStore {
    session: Option<Session<imap::Connection>>,
    creds: Creds,
    selected: Option<String>,
    include: Vec<String>,
    exclude: Vec<String>,
}

impl Drop for ImapStore {
    fn drop(&mut self) {
        if let Some(mut s) = self.session.take() {
            let _ = s.logout();
        }
    }
}

impl ImapStore {
    pub fn from_config(
        data: &crate::config::ConfigData,
        include: Vec<String>,
        exclude: Vec<String>,
    ) -> anyhow::Result<Self> {
        let creds = Creds {
            host: data.host.clone(),
            user: data.user.clone(),
            password: data.password.clone(),
            insecure: data.insecure.unwrap_or(false),
        };
        tracing::debug!("🔌 Connecting to IMAP {} as {}...", creds.host, creds.user);
        let session = Self::connect(&creds)?;
        tracing::debug!("✅ Connected to {} as {}", creds.host, creds.user);
        Ok(Self {
            session: Some(session),
            creds,
            selected: None,
            include,
            exclude,
        })
    }

    pub fn logout(self) -> anyhow::Result<()> {
        // Drop will handle logout
        Ok(())
    }

    fn connect(creds: &Creds) -> anyhow::Result<Session<imap::Connection>> {
        let client = ClientBuilder::new(&creds.host, 993)
            .danger_skip_tls_verify(creds.insecure)
            .connect()?;
        match client.login(&creds.user, &creds.password) {
            Ok(s) => Ok(s),
            Err((e, _)) => {
                tracing::error!("🚨 [IMAP] {}", e);
                Err(e.into())
            }
        }
    }

    fn with_retry<T>(
        &mut self,
        mut op: impl FnMut(&mut Session<imap::Connection>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut last_err = None;
        for attempt in 0..=MAX_RETRIES {
            let session = self
                .session
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("Session not available"))?;
            match op(session) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    if !is_connection_error(&e) || attempt == MAX_RETRIES {
                        return Err(e);
                    }
                    let delay = RETRY_BASE_DELAY_MS * 2_u64.pow(attempt);
                    tracing::warn!("⚠️  Connection lost, retrying in {}ms... (attempt {}/{})", delay, attempt + 1, MAX_RETRIES);
                    thread::sleep(Duration::from_millis(delay));
                    if let Err(reconn_err) = self.reconnect() {
                        tracing::error!("🚨 Reconnection failed: {}", reconn_err);
                        return Err(reconn_err);
                    }
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Unknown retry failure")))
    }

    fn reconnect(&mut self) -> anyhow::Result<()> {
        if let Some(mut s) = self.session.take() {
            let _ = s.logout();
        }
        tracing::debug!("🔄 Reconnecting to {}...", self.creds.host);
        self.session = Some(Self::connect(&self.creds)?);
        if let Some(ref mbox) = self.selected.clone() {
            self.with_retry(|s| {
                s.select(mbox)?;
                Ok(())
            })?;
        }
        Ok(())
    }

    fn select_impl(&mut self, mailbox: &str) -> anyhow::Result<imap::types::Mailbox> {
        let encoded = encode_mailbox_name(mailbox);
        let result = self.with_retry(|s| {
            let m = s.select(&encoded)?;
            Ok(m)
        });
        if let Ok(ref m) = result {
            tracing::debug!("📂 SELECT {} returned EXISTS={} UIDVALIDITY={:?} UIDNEXT={:?}", mailbox, m.exists, m.uid_validity, m.uid_next);
            self.selected = Some(mailbox.to_string());
        }
        result
    }

    fn uid_search_impl(&mut self, criteria: &str) -> anyhow::Result<HashSet<u32>> {
        self.with_retry(|s| {
            let r = s.uid_search(criteria)?;
            Ok(r)
        })
    }

    fn uid_fetch_impl(&mut self, uid_set: &str, query: &str) -> anyhow::Result<imap::types::Fetches> {
        self.with_retry(|s| {
            let f = s.uid_fetch(uid_set, query)?;
            Ok(f)
        })
    }

    fn fetch_impl(&mut self, seq_set: &str, query: &str) -> anyhow::Result<imap::types::Fetches> {
        self.with_retry(|s| {
            let f = s.fetch(seq_set, query)?;
            Ok(f)
        })
    }

    fn create_impl(&mut self, mailbox: &str) -> anyhow::Result<()> {
        let encoded = encode_mailbox_name(mailbox);
        self.with_retry(|s| {
            s.create(&encoded)?;
            Ok(())
        })
    }

    fn append_with_flags_impl(
        &mut self,
        mailbox: &str,
        body: &[u8],
        flags: Vec<imap::types::Flag>,
    ) -> anyhow::Result<()> {
        let encoded = encode_mailbox_name(mailbox);
        self.with_retry(|s| {
            s.append(&encoded, body)
                .flags(flags.iter().cloned())
                .finish()?;
            Ok(())
        })
    }

    fn append_no_flags_impl(&mut self, mailbox: &str, body: &[u8]) -> anyhow::Result<()> {
        let encoded = encode_mailbox_name(mailbox);
        self.with_retry(|s| {
            s.append(&encoded, body).finish()?;
            Ok(())
        })
    }
}

// ── EmailStore impl for IMAP ────────────────────────────────────────────────

impl EmailStore for ImapStore {
    fn list_mailboxes(&mut self) -> anyhow::Result<Vec<String>> {
        let include = self.include.join(" ");
        let list = self.with_retry(|s| {
            let list = s.list(Some(&include), Some("*"))?;
            Ok(list)
        })?;
        let mut mailboxes: Vec<String> = list
            .iter()
            .filter(|i| !has_noselect(i.attributes()))
            .map(|i| decode_mailbox_name(i.name()))
            .filter(|i| !self.exclude.contains(i))
            .collect();
        mailboxes.sort_unstable();
        mailboxes.dedup();
        tracing::debug!("📁 Listed {} mailboxes: {:?}", mailboxes.len(), &mailboxes[..mailboxes.len().min(20)]);
        Ok(mailboxes)
    }

    fn select(&mut self, mailbox: &str) -> anyhow::Result<MailboxInfo> {
        let m = self.select_impl(mailbox)?;
        Ok(MailboxInfo { exists: m.exists })
    }

    fn fetch_all_uids(&mut self, expected_count: u32) -> anyhow::Result<Vec<u32>> {
        let mut uids: Vec<u32> = match self.uid_search_impl("ALL") {
            Ok(set) => {
                let mut v: Vec<u32> = set.into_iter().collect();
                v.sort_unstable();
                v
            }
            Err(e) => {
                tracing::warn!("UID SEARCH ALL failed: {}, falling back to FETCH", e);
                Vec::new()
            }
        };

        tracing::debug!("🔍 UID SEARCH returned {} UIDs, expected {}", uids.len(), expected_count);

        if uids.len() != expected_count as usize {
            let mut fallback_uids: Vec<u32> = Vec::with_capacity(expected_count as usize);
            let mut seq: u32 = 1;
            while seq <= expected_count {
                let end = (seq + HEADER_BATCH_SIZE as u32 - 1).min(expected_count);
                let seq_set = format!("{}:{}", seq, end);
                let fetch = match self.fetch_impl(&seq_set, "(UID)") {
                    Ok(f) => f,
                    Err(e) => {
                        tracing::warn!("Fallback FETCH {} failed: {}", seq_set, e);
                        break;
                    }
                };
                for msg in fetch.iter() {
                    if let Some(uid) = msg.uid {
                        fallback_uids.push(uid);
                    }
                }
                seq = end + 1;
            }
            fallback_uids.sort_unstable();
            fallback_uids.dedup();
            tracing::debug!("🔍 Fallback FETCH returned {} UIDs", fallback_uids.len());
            if fallback_uids.len() >= uids.len() {
                uids = fallback_uids;
            }
        }
        Ok(uids)
    }

    fn fetch_msg_ids(&mut self, uids: &[u32]) -> anyhow::Result<Vec<(u32, Option<String>)>> {
        let mut result = Vec::new();
        for chunk in uids.chunks(HEADER_BATCH_SIZE) {
            let uid_set = chunk.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",");
            let fetch = match self.uid_fetch_impl(&uid_set, "(UID BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)])") {
                Ok(f) => f,
                Err(_) => continue,
            };
            for msg in fetch.iter() {
                let uid = msg.uid.unwrap_or(0);
                if uid == 0 {
                    continue;
                }
                let msg_id = extract_msg_id_from_header(msg);
                result.push((uid, msg_id));
            }
        }
        Ok(result)
    }

    fn fetch_bodies_with_flags(&mut self, uids: &[u32]) -> anyhow::Result<Vec<FetchedMsg>> {
        let mut result = Vec::new();
        for chunk in uids.chunks(BODY_BATCH_SIZE) {
            let uid_set = chunk.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",");
            let fetch = match self.uid_fetch_impl(&uid_set, "(UID BODY[] FLAGS)") {
                Ok(f) => f,
                Err(_) => continue,
            };
            for msg in fetch.iter() {
                let uid = msg.uid.unwrap_or(0);
                if uid == 0 {
                    continue;
                }
                let body = msg.body().unwrap_or_default().to_vec();
                let flags: Vec<MailFlag> = msg
                    .flags()
                    .iter()
                    .filter_map(imap_flag_to_mailflag)
                    .collect();
                result.push(FetchedMsg { uid, body, flags });
            }
        }
        Ok(result)
    }

    fn append(&mut self, mailbox: &str, body: &[u8], flags: &[MailFlag], _msg_id: &str) -> anyhow::Result<()> {
        let imap_flags: Vec<imap::types::Flag> = flags
            .iter()
            .filter_map(mailflag_to_imap_flag)
            .collect();

        let all_flags = imap_flags.clone();
        let safe_flags: Vec<imap::types::Flag> = all_flags
            .iter()
            .filter(|f| {
                matches!(
                    f,
                    imap::types::Flag::Seen
                        | imap::types::Flag::Answered
                        | imap::types::Flag::Flagged
                        | imap::types::Flag::Draft
                )
            })
            .cloned()
            .collect();

        if let Err(_) = self.append_with_flags_impl(mailbox, body, all_flags.clone()) {
            if !safe_flags.is_empty() && safe_flags.len() < all_flags.len() {
                if let Err(_) = self.append_with_flags_impl(mailbox, body, safe_flags) {
                    self.append_no_flags_impl(mailbox, body)?;
                }
            } else {
                self.append_no_flags_impl(mailbox, body)?;
            }
        }
        Ok(())
    }

    fn create_mailbox(&mut self, name: &str) -> anyhow::Result<()> {
        self.create_impl(name)?;
        Ok(())
    }

    fn get_existing_msg_ids(&mut self) -> anyhow::Result<HashSet<String>> {
        let uids = match self.uid_search_impl("ALL") {
            Ok(set) => {
                let mut v: Vec<u32> = set.into_iter().collect();
                v.sort_unstable();
                v
            }
            Err(_) => return Ok(HashSet::new()),
        };

        let mut msg_ids = HashSet::new();
        for chunk in uids.chunks(HEADER_BATCH_SIZE) {
            let uid_set = chunk.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",");
            let fetch = match self.uid_fetch_impl(&uid_set, "(UID BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)])") {
                Ok(f) => f,
                Err(_) => continue,
            };
            for msg in fetch.iter() {
                if let Some(id) = extract_msg_id_from_header(msg) {
                    msg_ids.insert(id);
                } else if let Some(uid) = msg.uid {
                    msg_ids.insert(format!("__NOMSGID__:{uid}"));
                }
            }
        }
        Ok(msg_ids)
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// Reporting types
// ═════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Default)]
struct SkipStats {
    missing_uid: usize,
    header_fetch_failed: usize,
    body_fetch_failed: usize,
    body_missing: usize,
    append_failed: usize,
}

impl SkipStats {
    fn total(&self) -> usize {
        self.missing_uid
            + self.header_fetch_failed
            + self.body_fetch_failed
            + self.body_missing
            + self.append_failed
    }

    fn integrity_total(&self) -> usize {
        self.total()
    }

    fn is_empty(&self) -> bool {
        self.total() == 0
    }

    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.missing_uid > 0 {
            parts.push(format!("{} missing UID", self.missing_uid));
        }
        if self.header_fetch_failed > 0 {
            parts.push(format!("{} header fetch failed", self.header_fetch_failed));
        }
        if self.body_fetch_failed > 0 {
            parts.push(format!("{} body fetch failed", self.body_fetch_failed));
        }
        if self.body_missing > 0 {
            parts.push(format!("{} body missing", self.body_missing));
        }
        if self.append_failed > 0 {
            parts.push(format!("{} append failed", self.append_failed));
        }
        if parts.is_empty() {
            "none".to_string()
        } else {
            parts.join(" | ")
        }
    }
}

#[derive(Debug, Default)]
pub struct MailboxReport {
    src_mailbox: String,
    dst_mailbox: String,
    total_messages: u32,
    existing: usize,
    copied: usize,
    skipped: SkipStats,
    would_copy: usize,
    integrity_ok: bool,
    missing_uids: Vec<u32>,
}

impl MailboxReport {
    pub fn to_lines(&self) -> Vec<String> {
        let total_processed = self.copied + self.skipped.integrity_total() + self.existing + self.would_copy;
        let status = if self.integrity_ok && total_processed == self.total_messages as usize {
            "✅"
        } else {
            "⚠️"
        };

        let mut lines = Vec::new();
        lines.push(format!(
            "   {status} {} → {}  (total={}, exist={}, copy={}, skip={})",
            self.src_mailbox, self.dst_mailbox,
            self.total_messages, self.existing, self.copied, self.skipped.total(),
        ));

        if !self.skipped.is_empty() {
            lines.push(format!("      └─ skipped: {}", self.skipped.summary()));
        }

        if !self.integrity_ok {
            lines.push(format!(
                "      🚨 INTEGRITY CHECK FAILED: processed {} but mailbox reported {} messages",
                total_processed, self.total_messages
            ));
        }

        if !self.missing_uids.is_empty() {
            lines.push(format!(
                "      🚨 {} UID(s) missing during fetch: {:?}",
                self.missing_uids.len(),
                &self.missing_uids[..self.missing_uids.len().min(10)]
            ));
        }
        lines
    }
}

#[derive(Debug, Default)]
pub struct SyncReport {
    pub mailboxes: Vec<MailboxReport>,
    pub missing_mailboxes: Vec<(String, String)>,
}

impl SyncReport {
    pub fn to_lines(&self, account_label: &str, duration: HumanDuration, dry_run: bool) -> Vec<String> {
        let total_messages: u32 = self.mailboxes.iter().map(|m| m.total_messages).sum();
        let total_existing: usize = self.mailboxes.iter().map(|m| m.existing).sum();
        let total_copied: usize = self.mailboxes.iter().map(|m| m.copied).sum();
        let total_skipped: usize = self.mailboxes.iter().map(|m| m.skipped.total()).sum();
        let integrity_failures: usize = self.mailboxes.iter().filter(|m| !m.integrity_ok).count();
        let total_missing_uids: usize = self.mailboxes.iter().map(|m| m.missing_uids.len()).sum();

        let mut lines = Vec::new();
        lines.push(String::new());

        // Main table with per-mailbox details
        let mut table = Table::new();
        table.load_preset(UTF8_FULL)
            .apply_modifier(UTF8_ROUND_CORNERS)
            .set_content_arrangement(ContentArrangement::DynamicFullWidth);
        table.set_header(vec![
            Cell::new("Origem").add_attribute(Attribute::Bold).fg(Color::Cyan),
            Cell::new("Destino").add_attribute(Attribute::Bold).fg(Color::Cyan),
            Cell::new("Total").add_attribute(Attribute::Bold).fg(Color::Cyan),
            Cell::new("Existem").add_attribute(Attribute::Bold).fg(Color::Cyan),
            Cell::new("Copiados").add_attribute(Attribute::Bold).fg(Color::Cyan),
            Cell::new("Ignorados").add_attribute(Attribute::Bold).fg(Color::Cyan),
            Cell::new("Status").add_attribute(Attribute::Bold).fg(Color::Cyan),
        ]);
        table.set_constraints(vec![
            ColumnConstraint::LowerBoundary(Width::Fixed(18)),
            ColumnConstraint::LowerBoundary(Width::Fixed(18)),
            ColumnConstraint::UpperBoundary(Width::Fixed(7)),
            ColumnConstraint::UpperBoundary(Width::Fixed(9)),
            ColumnConstraint::UpperBoundary(Width::Fixed(10)),
            ColumnConstraint::UpperBoundary(Width::Fixed(11)),
            ColumnConstraint::UpperBoundary(Width::Fixed(8)),
        ]);

        for mbox in &self.mailboxes {
            let status_cell = if mbox.integrity_ok {
                Cell::new("✅ OK").fg(Color::Green)
            } else {
                Cell::new("⚠️ Fail").fg(Color::Yellow)
            };
            table.add_row(vec![
                Cell::new(&mbox.src_mailbox),
                Cell::new(&mbox.dst_mailbox),
                Cell::new(mbox.total_messages),
                Cell::new(mbox.existing),
                Cell::new(mbox.copied),
                Cell::new(mbox.skipped.total()),
                status_cell,
            ]);
        }

        // Total row
        table.add_row(vec![
            Cell::new("TOTAL").add_attribute(Attribute::Bold),
            Cell::new(""),
            Cell::new(total_messages).add_attribute(Attribute::Bold),
            Cell::new(total_existing).add_attribute(Attribute::Bold),
            Cell::new(total_copied).add_attribute(Attribute::Bold),
            Cell::new(total_skipped).add_attribute(Attribute::Bold),
            Cell::new(""),
        ]);

        let table_str = table.to_string();
        lines.push(format!(
            "📊 Account: {} ({})",
            account_label,
            if dry_run { "DRY RUN" } else { "LIVE" }
        ));
        lines.push(table_str);

        // Warnings table if needed
        if !self.missing_mailboxes.is_empty() || integrity_failures > 0 || total_missing_uids > 0 {
            let mut warn_table = Table::new();
            warn_table.load_preset(UTF8_FULL)
                .apply_modifier(UTF8_ROUND_CORNERS)
                .set_content_arrangement(ContentArrangement::Dynamic);
            warn_table.set_header(vec![Cell::new("⚠️  Avisos").add_attribute(Attribute::Bold).fg(Color::Yellow)]);

            if !self.missing_mailboxes.is_empty() {
                for (src, dst) in &self.missing_mailboxes {
                    warn_table.add_row(vec![Cell::new(format!("Caixa não criada: {src} → {dst}"))]);
                }
            }
            if integrity_failures > 0 {
                warn_table.add_row(vec![Cell::new(format!(
                    "{} caixa(s) falharam na verificação de integridade",
                    integrity_failures
                ))]);
            }
            if total_missing_uids > 0 {
                warn_table.add_row(vec![Cell::new(format!(
                    "{} UID(s) desapareceram durante o fetch",
                    total_missing_uids
                ))]);
            }
            lines.push(warn_table.to_string());
        }

        lines.push(format!("⏱️  Total time: {}", duration));
        lines.push(String::new());
        lines
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// Sync Engine (generic)
// ═════════════════════════════════════════════════════════════════════════════

pub fn sync_stores(
    src: &mut dyn EmailStore,
    dst: &mut dyn EmailStore,
    folder_map: &HashMap<String, String>,
    dry_run: bool,
    account_label: &str,
    multi: &MultiProgress,
) -> anyhow::Result<(SyncReport, Duration)> {
    let started = Instant::now();
    let list_included = src.list_mailboxes()?;

    let pb = multi.add(ProgressBar::new(0));
    let pb_style = ProgressStyle::with_template(
        "{prefix} [{bar:25.cyan/blue}] {pos}/{len} {msg}"
    )
    .unwrap()
    .progress_chars("█▉▊▋▌▍▎▏  ");
    pb.set_style(pb_style);
    pb.set_prefix(account_label.to_string());
    pb.set_message("Resolving mailboxes...");

    let mut report = SyncReport::default();

    for mailbox in list_included.iter() {
        let dst_mailbox = folder_map
            .get(mailbox.as_str())
            .cloned()
            .unwrap_or_else(|| mailbox.clone());

        pb.set_message(format!("Selecting {mailbox}..."));

        let mbox = match src.select(mailbox) {
            Ok(m) => m,
            Err(e) => {
                tracing::error!("🚨 [{mailbox}] SELECT Error: {e}");
                report.missing_mailboxes.push((mailbox.clone(), "SELECT failed".to_string()));
                continue;
            }
        };

        // Resolve destination mailbox, with fallback to standard English names
        let mut resolved_mailbox = dst_mailbox.clone();
        if let Err(_e) = ensure_mailbox_exists(dst, &resolved_mailbox, dry_run) {
            if let Some(fallback) = try_standard_fallback(dst, &resolved_mailbox) {
                tracing::info!(
                    "📂 [{mailbox}] → [{dst_mailbox}] not found, using standard fallback: {fallback}"
                );
                resolved_mailbox = fallback;
            } else if let Err(e) = ensure_mailbox_exists(dst, &resolved_mailbox, dry_run) {
                tracing::error!(
                    "🚨 [{mailbox}] → [{dst_mailbox}] Cannot create destination mailbox: {e}"
                );
                report.missing_mailboxes.push((mailbox.clone(), dst_mailbox.clone()));
                continue;
            }
        }

        if mbox.exists == 0 {
            report.mailboxes.push(MailboxReport {
                src_mailbox: mailbox.clone(),
                dst_mailbox: resolved_mailbox.clone(),
                total_messages: 0,
                integrity_ok: true,
                ..Default::default()
            });
            continue;
        }

        if let Err(e) = dst.select(&resolved_mailbox) {
            tracing::error!(
                "🚨 [{mailbox} → {resolved_mailbox}] DST SELECT Error: {e}"
            );
            report.missing_mailboxes.push((mailbox.clone(), resolved_mailbox.clone()));
            continue;
        }

        pb.reset();
        pb.set_length(mbox.exists as u64);
        pb.set_position(0);
        pb.set_message(format!("{mailbox} → {resolved_mailbox}: reading destination index..."));

        let dst_msg_ids = match dst.get_existing_msg_ids() {
            Ok(set) => set,
            Err(e) => {
                tracing::error!(
                    "🚨 [{mailbox} → {resolved_mailbox}] Failed to read destination index: {e}"
                );
                report.missing_mailboxes.push((mailbox.clone(), resolved_mailbox.clone()));
                continue;
            }
        };
        if !dst_msg_ids.is_empty() {
            tracing::debug!("   {mailbox} → {resolved_mailbox}: {} messages already on destination", dst_msg_ids.len());
        }

        pb.set_message(format!("{mailbox} → {resolved_mailbox}: scanning..."));

        let mut mbox_report = MailboxReport {
            src_mailbox: mailbox.clone(),
            dst_mailbox: resolved_mailbox.clone(),
            total_messages: mbox.exists,
            ..Default::default()
        };

        let src_uids = match src.fetch_all_uids(mbox.exists) {
            Ok(uids) => uids,
            Err(e) => {
                tracing::error!("🚨 [{mailbox}] Failed to enumerate source UIDs: {e}");
                mbox_report.integrity_ok = false;
                report.mailboxes.push(mbox_report);
                continue;
            }
        };

        if src_uids.is_empty() {
            report.mailboxes.push(mbox_report);
            continue;
        }

        for chunk in src_uids.chunks(HEADER_BATCH_SIZE) {
            let headers = match src.fetch_msg_ids(chunk) {
                Ok(h) => h,
                Err(e) => {
                    tracing::error!("🚨 [{mailbox}] HEADER FETCH Error: {e}");
                    mbox_report.skipped.header_fetch_failed += chunk.len();
                    pb.inc(chunk.len() as u64);
                    continue;
                }
            };

            let mut returned_uids: HashSet<u32> = HashSet::new();
            let mut to_fetch: Vec<(u32, String)> = Vec::new();

            for (uid, msg_id_opt) in headers {
                returned_uids.insert(uid);
                let msg_id = match msg_id_opt {
                    Some(id) if !id.is_empty() => id,
                    _ => format!("__NOMSGID__:{uid}"),
                };

                if dst_msg_ids.contains(&msg_id) {
                    mbox_report.existing += 1;
                    pb.inc(1);
                } else {
                    to_fetch.push((uid, msg_id));
                }
            }

            for &expected_uid in chunk {
                if !returned_uids.contains(&expected_uid) {
                    mbox_report.missing_uids.push(expected_uid);
                    mbox_report.skipped.missing_uid += 1;
                }
            }

            if dry_run {
                for (_, _msg_id) in &to_fetch {
                    mbox_report.would_copy += 1;
                    pb.inc(1);
                    pb.set_message(format!(
                        "{} | total={} | would={} | skip={}",
                        mailbox,
                        mbox_report.total_messages,
                        mbox_report.would_copy,
                        mbox_report.skipped.total()
                    ));
                }
            } else {
                for body_chunk in to_fetch.chunks(BODY_BATCH_SIZE) {
                    let uids_only: Vec<u32> = body_chunk.iter().map(|(uid, _)| *uid).collect();
                    let bodies = match src.fetch_bodies_with_flags(&uids_only) {
                        Ok(b) => b,
                        Err(e) => {
                            tracing::error!(
                                "🚨 [{mailbox}] BODY FETCH Error: {e}"
                            );
                            mbox_report.skipped.body_fetch_failed += body_chunk.len();
                            pb.inc(body_chunk.len() as u64);
                            continue;
                        }
                    };

                    let mut uid_to_msg_id: HashMap<u32, String> =
                        body_chunk.iter().map(|(u, id)| (*u, id.clone())).collect();

                    let mut body_returned_uids: HashSet<u32> = HashSet::new();

                    for msg in bodies {
                        body_returned_uids.insert(msg.uid);

                        let msg_id = match uid_to_msg_id.remove(&msg.uid) {
                            Some(id) => id,
                            None => {
                                mbox_report.skipped.body_missing += 1;
                                pb.inc(1);
                                continue;
                            }
                        };

                        match dst.append(&resolved_mailbox, &msg.body, &msg.flags, &msg_id) {
                            Ok(_) => {
                                mbox_report.copied += 1;
                                pb.inc(1);
                                pb.set_message(format!(
                                    "{} | total={} | exist={} | copy={} | skip={}",
                                    mailbox,
                                    mbox_report.total_messages,
                                    mbox_report.existing,
                                    mbox_report.copied,
                                    mbox_report.skipped.total()
                                ));
                            }
                            Err(e) => {
                                tracing::error!(
                                    "🚨 [{mailbox} → {resolved_mailbox}] APPEND Error {msg_id}: {e}"
                                );
                                mbox_report.skipped.append_failed += 1;
                                pb.inc(1);
                            }
                        }
                    }

                    for (&expected_uid, msg_id) in &uid_to_msg_id {
                        tracing::error!(
                            "🚨 [{mailbox}] BODY FETCH missing response for UID={expected_uid} {msg_id}"
                        );
                        mbox_report.skipped.body_missing += 1;
                        pb.inc(1);
                    }
                }
            }
        }

        let total_processed = mbox_report.copied
            + mbox_report.skipped.integrity_total()
            + mbox_report.existing
            + mbox_report.would_copy;
        mbox_report.integrity_ok = total_processed == mbox_report.total_messages as usize
            && mbox_report.missing_uids.is_empty();

        report.mailboxes.push(mbox_report);
    }

    if dry_run {
        let total_would: usize = report.mailboxes.iter().map(|m| m.would_copy).sum();
        let total_existing: usize = report.mailboxes.iter().map(|m| m.existing).sum();
        let total_skipped: usize = report.mailboxes.iter().map(|m| m.skipped.total()).sum();
        pb.finish_with_message(format!(
            "{} — Dry run complete: {} would copy | {} exist | {} skip",
            account_label, total_would, total_existing, total_skipped
        ));
        multi.remove(&pb);
    } else {
        let total_copied: usize = report.mailboxes.iter().map(|m| m.copied).sum();
        let total_existing: usize = report.mailboxes.iter().map(|m| m.existing).sum();
        let total_skipped: usize = report.mailboxes.iter().map(|m| m.skipped.total()).sum();
        pb.finish_with_message(format!(
            "{} — Done: {} copied | {} existed | {} skip",
            account_label, total_copied, total_existing, total_skipped
        ));
        multi.remove(&pb);
    }

    let duration = started.elapsed();
    Ok((report, duration))
}

/// Try to find a standard English mailbox equivalent on the destination
/// when the mapped Portuguese name doesn't exist.
fn try_standard_fallback(dst: &mut dyn EmailStore, name: &str) -> Option<String> {
    let base = name.rsplit_once('.').map(|(_, b)| b).unwrap_or(name);
    let lower = base.to_lowercase();

    let candidates: &[&str] = match lower.as_str() {
        "enviadas" | "enviada" | "itens enviados" | "itens_enviados" => {
            &["Sent", "INBOX.Sent"]
        }
        "rascunhos" | "rascunho" | "drafts" => {
            &["Drafts", "INBOX.Drafts"]
        }
        "lixo" | "lixeira" | "itens excluidos" | "itens_excluidos" | "itens excluídos" | "itens_excluídos" => {
            &["Trash", "INBOX.Trash", "Deleted Items", "INBOX.Deleted Items"]
        }
        "spam" | "junk" => {
            &["Spam", "Junk", "INBOX.Spam", "INBOX.Junk"]
        }
        _ => return None,
    };

    for candidate in candidates {
        if dst.select(candidate).is_ok() {
            return Some(candidate.to_string());
        }
    }
    None
}

fn ensure_mailbox_exists(
    dst: &mut dyn EmailStore,
    mailbox: &str,
    dry_run: bool,
) -> anyhow::Result<()> {
    if dst.select(mailbox).is_ok() {
        return Ok(());
    }
    if dry_run {
        return Err(anyhow::anyhow!(
            "Mailbox '{}' does not exist on destination (would need creation)",
            mailbox
        ));
    }
    match dst.create_mailbox(mailbox) {
        Ok(_) => {
            tracing::debug!("📁 Created destination mailbox: {}", mailbox);
            dst.select(mailbox)?;
            Ok(())
        }
        Err(e) => Err(anyhow::anyhow!(
            "Failed to create mailbox '{}': {}. Please create it manually.",
            mailbox,
            e
        )),
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// Utilities
// ═════════════════════════════════════════════════════════════════════════════

fn extract_msg_id_from_header(msg: &Fetch) -> Option<String> {
    let hdr = msg.header()?;
    extract_msg_id_from_bytes(hdr)
}

pub fn extract_msg_id_from_bytes(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    for line in text.lines() {
        if line.len() > 11 {
            let lower = line.to_lowercase();
            if lower.starts_with("message-id:") {
                let id = line.splitn(2, ':').nth(1).unwrap_or("").trim();
                if !id.is_empty() {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

fn has_noselect(attributes: &[NameAttribute]) -> bool {
    attributes.iter().any(|attr| match attr {
        NameAttribute::NoSelect => true,
        NameAttribute::Extension(ext) => ext.eq_ignore_ascii_case("NonExistent"),
        _ => false,
    })
}

fn is_connection_error(err: &anyhow::Error) -> bool {
    err.chain().any(|e| {
        let msg = e.to_string().to_lowercase();
        msg.contains("connection closed")
            || msg.contains("connection lost")
            || msg.contains("connection reset")
            || msg.contains("broken pipe")
            || msg.contains("unexpected eof")
    })
}

fn imap_flag_to_mailflag(flag: &imap::types::Flag) -> Option<MailFlag> {
    match flag {
        imap::types::Flag::Seen => Some(MailFlag::Seen),
        imap::types::Flag::Answered => Some(MailFlag::Answered),
        imap::types::Flag::Flagged => Some(MailFlag::Flagged),
        imap::types::Flag::Draft => Some(MailFlag::Draft),
        imap::types::Flag::Deleted => Some(MailFlag::Deleted),
        imap::types::Flag::Recent => Some(MailFlag::Recent),
        imap::types::Flag::Custom(s) => Some(MailFlag::Custom(s.to_string())),
        _ => None,
    }
}

fn mailflag_to_imap_flag(flag: &MailFlag) -> Option<imap::types::Flag<'_>> {
    match flag {
        MailFlag::Seen => Some(imap::types::Flag::Seen),
        MailFlag::Answered => Some(imap::types::Flag::Answered),
        MailFlag::Flagged => Some(imap::types::Flag::Flagged),
        MailFlag::Draft => Some(imap::types::Flag::Draft),
        MailFlag::Deleted => Some(imap::types::Flag::Deleted),
        MailFlag::Recent => Some(imap::types::Flag::Recent),
        MailFlag::Custom(s) => Some(imap::types::Flag::Custom(s.clone().into())),
    }
}
