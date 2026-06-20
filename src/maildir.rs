use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::store::{EmailStore, FetchedMsg, MailboxInfo, MailFlag};

pub struct MaildirStore {
    base_path: PathBuf,
    current_mailbox: Option<String>,
    files: Vec<PathBuf>,
    content_hashes: HashSet<String>,
}

impl MaildirStore {
    pub fn new(base_path: PathBuf) -> Self {
        Self {
            base_path,
            current_mailbox: None,
            files: Vec::new(),
            content_hashes: HashSet::new(),
        }
    }

    fn mailbox_path(&self, mailbox: &str) -> PathBuf {
        let mut path = self.base_path.clone();
        if mailbox.eq_ignore_ascii_case("INBOX") {
            // INBOX resides at base_path directly
        } else if mailbox.starts_with("INBOX.") {
            let rest = &mailbox[6..];
            for part in rest.split('.') {
                path.push(format!(".{}", part));
            }
        } else {
            for part in mailbox.split('.') {
                path.push(format!(".{}", part));
            }
        }
        path
    }

    fn cur_path(&self, mailbox: &str) -> PathBuf {
        self.mailbox_path(mailbox).join("cur")
    }

    fn ensure_maildir_dirs(&self, mailbox: &str) -> anyhow::Result<()> {
        let mpath = self.mailbox_path(mailbox);
        fs::create_dir_all(mpath.join("cur"))?;
        fs::create_dir_all(mpath.join("new"))?;
        fs::create_dir_all(mpath.join("tmp"))?;
        Ok(())
    }

    fn list_maildir_files(&self, mailbox: &str) -> anyhow::Result<Vec<PathBuf>> {
        let cur = self.cur_path(mailbox);
        if !cur.exists() {
            return Ok(Vec::new());
        }
        let mut files: Vec<PathBuf> = fs::read_dir(cur)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        Ok(files)
    }

    fn scan_maildir_subdirs(
        base: &Path,
        prefix: &str,
        out: &mut Vec<String>,
    ) -> anyhow::Result<()> {
        if !base.is_dir() {
            return Ok(());
        }
        for entry in fs::read_dir(base)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.starts_with('.') {
                continue;
            }
            let sub = &name_str[1..];
            let full = if prefix.is_empty() {
                sub.to_string()
            } else {
                format!("{}.{}", prefix, sub)
            };
            out.push(full.clone());
            Self::scan_maildir_subdirs(&path, &full, out)?;
        }
        Ok(())
    }

    fn parse_flags_from_filename(filename: &str) -> Vec<MailFlag> {
        let mut flags = Vec::new();
        if let Some(pos) = filename.find(":2,") {
            let flag_str = &filename[pos + 3..];
            for c in flag_str.chars() {
                match c {
                    'S' => flags.push(MailFlag::Seen),
                    'R' => flags.push(MailFlag::Answered),
                    'F' => flags.push(MailFlag::Flagged),
                    'D' => flags.push(MailFlag::Draft),
                    'T' => flags.push(MailFlag::Deleted),
                    _ => {}
                }
            }
        }
        flags
    }

    fn flags_to_maildir_suffix(flags: &[MailFlag]) -> String {
        let mut chars: Vec<char> = Vec::new();
        for f in flags {
            match f {
                MailFlag::Seen => chars.push('S'),
                MailFlag::Answered => chars.push('R'),
                MailFlag::Flagged => chars.push('F'),
                MailFlag::Draft => chars.push('D'),
                MailFlag::Deleted => chars.push('T'),
                _ => {}
            }
        }
        chars.sort_unstable();
        chars.dedup();
        if chars.is_empty() {
            String::new()
        } else {
            format!(":2,{}", chars.into_iter().collect::<String>())
        }
    }

    fn content_hash(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        let result = hasher.finalize();
        result.iter().map(|b| format!("{:02x}", b)).collect()
    }

    fn msgid_hash(msg_id: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(msg_id.as_bytes());
        let result = hasher.finalize();
        result[..8].iter().map(|b| format!("{:02x}", b)).collect()
    }

    fn build_filename(msg_id: &str, flags: &[MailFlag]) -> String {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let hash = Self::msgid_hash(msg_id);
        let hostname = "localhost";
        let suffix = Self::flags_to_maildir_suffix(flags);
        format!("{}.M{}.{}M{}", timestamp, hash, hostname, suffix)
    }
}

impl EmailStore for MaildirStore {
    fn list_mailboxes(&mut self) -> anyhow::Result<Vec<String>> {
        let mut mailboxes = Vec::new();
        if !self.base_path.exists() || !self.base_path.is_dir() {
            return Ok(mailboxes);
        }
        mailboxes.push("INBOX".to_string());
        // Subdirectories directly under base_path are INBOX subfolders
        Self::scan_maildir_subdirs(&self.base_path, "INBOX", &mut mailboxes)?;
        mailboxes.sort_unstable();
        mailboxes.dedup();
        Ok(mailboxes)
    }

    fn select(&mut self, mailbox: &str) -> anyhow::Result<MailboxInfo> {
        self.ensure_maildir_dirs(mailbox)?;
        self.files = self.list_maildir_files(mailbox)?;
        self.current_mailbox = Some(mailbox.to_string());

        // Index content hashes of all existing files for deduplication
        self.content_hashes.clear();
        for path in &self.files {
            if let Ok(content) = fs::read(path) {
                self.content_hashes.insert(Self::content_hash(&content));
            }
        }

        Ok(MailboxInfo {
            exists: self.files.len() as u32,
        })
    }

    fn fetch_all_uids(&mut self, _expected_count: u32) -> anyhow::Result<Vec<u32>> {
        Ok((1..=self.files.len() as u32).collect())
    }

    fn fetch_msg_ids(&mut self, uids: &[u32]) -> anyhow::Result<Vec<(u32, Option<String>)>> {
        let mut result = Vec::new();
        for &uid in uids {
            let idx = (uid as usize).saturating_sub(1);
            if let Some(path) = self.files.get(idx) {
                if let Ok(content) = fs::read(path) {
                    let msg_id = extract_msg_id_from_bytes(&content);
                    result.push((uid, msg_id));
                }
            }
        }
        Ok(result)
    }

    fn fetch_bodies_with_flags(&mut self, uids: &[u32]) -> anyhow::Result<Vec<FetchedMsg>> {
        let mut result = Vec::new();
        for &uid in uids {
            let idx = (uid as usize).saturating_sub(1);
            if let Some(path) = self.files.get(idx) {
                if let Ok(content) = fs::read(path) {
                    let flags = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(Self::parse_flags_from_filename)
                        .unwrap_or_default();
                    result.push(FetchedMsg {
                        uid,
                        body: content,
                        flags,
                    });
                }
            }
        }
        Ok(result)
    }

    fn append(
        &mut self,
        mailbox: &str,
        body: &[u8],
        flags: &[MailFlag],
        msg_id: &str,
    ) -> anyhow::Result<()> {
        self.ensure_maildir_dirs(mailbox)?;

        // Deduplication by content hash
        let hash = Self::content_hash(body);
        if self.content_hashes.contains(&hash) {
            tracing::debug!("📄 Duplicate detected by content hash, skipping: {}", msg_id);
            return Ok(());
        }

        let cur = self.cur_path(mailbox);
        let filename = Self::build_filename(msg_id, flags);
        let path = cur.join(&filename);
        fs::write(&path, body)?;
        self.content_hashes.insert(hash);
        Ok(())
    }

    fn create_mailbox(&mut self, name: &str) -> anyhow::Result<()> {
        self.ensure_maildir_dirs(name)?;
        Ok(())
    }

    fn get_existing_msg_ids(&mut self) -> anyhow::Result<HashSet<String>> {
        let mut msg_ids = HashSet::new();
        for path in &self.files {
            if let Ok(content) = fs::read(path) {
                if let Some(msg_id) = extract_msg_id_from_bytes(&content) {
                    msg_ids.insert(msg_id);
                }
            }
        }
        Ok(msg_ids)
    }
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
