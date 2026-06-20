use std::collections::HashSet;

pub struct MailboxInfo {
    pub exists: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailFlag {
    Seen,
    Answered,
    Flagged,
    Draft,
    Deleted,
    Recent,
    Custom(String),
}

pub struct FetchedMsg {
    pub uid: u32,
    pub body: Vec<u8>,
    pub flags: Vec<MailFlag>,
}

pub trait EmailStore {
    fn list_mailboxes(&mut self) -> anyhow::Result<Vec<String>>;
    fn select(&mut self, mailbox: &str) -> anyhow::Result<MailboxInfo>;
    fn fetch_all_uids(&mut self, expected_count: u32) -> anyhow::Result<Vec<u32>>;
    fn fetch_msg_ids(&mut self, uids: &[u32]) -> anyhow::Result<Vec<(u32, Option<String>)>>;
    fn fetch_bodies_with_flags(&mut self, uids: &[u32]) -> anyhow::Result<Vec<FetchedMsg>>;
    fn append(&mut self, mailbox: &str, body: &[u8], flags: &[MailFlag], msg_id: &str) -> anyhow::Result<()>;
    fn create_mailbox(&mut self, name: &str) -> anyhow::Result<()>;
    fn get_existing_msg_ids(&mut self) -> anyhow::Result<HashSet<String>>;
}
