use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use clap_verbosity_flag::{InfoLevel, Verbosity};

/// Mail Synchronization Tool
#[derive(Parser)]
#[clap(name = "mail_sync", version)]
pub struct Cli {
    /// Path to Configuration File
    #[clap(short, long)]
    pub config: PathBuf,

    #[command(subcommand)]
    pub command: Command,

    #[command(flatten)]
    pub verbose: Verbosity<InfoLevel>,

    /// Number of parallel accounts to sync simultaneously
    #[arg(short = 'j', long)]
    pub threads: Option<usize>,
}

#[derive(Args)]
pub struct SyncArgs {
    /// Perform a dry run without actually copying emails
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args)]
pub struct BackupArgs {
    /// Backup from the source server
    #[arg(long)]
    pub from_source: bool,
    /// Backup from the destination server
    #[arg(long)]
    pub from_dest: bool,
    /// Backup directory (Maildir root)
    #[arg(short, long)]
    pub dir: PathBuf,
    /// Perform a dry run without actually copying emails
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args)]
pub struct RestoreArgs {
    /// Restore to the source server
    #[arg(long)]
    pub to_source: bool,
    /// Restore to the destination server
    #[arg(long)]
    pub to_dest: bool,
    /// Backup directory (Maildir root)
    #[arg(short, long)]
    pub dir: PathBuf,
    /// Perform a dry run without actually copying emails
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args)]
pub struct ListArgs {
    /// List folders from the source server (default)
    #[arg(long, group = "list_side")]
    pub from_source: bool,
    /// List folders from the destination server
    #[arg(long, group = "list_side")]
    pub from_dest: bool,
}

#[derive(Args)]
pub struct CheckArgs {
    /// Check source server accounts
    #[arg(long, group = "check_side")]
    pub from_source: bool,
    /// Check destination server accounts
    #[arg(long, group = "check_side")]
    pub from_dest: bool,
}

#[derive(Subcommand)]
pub enum Command {
    /// List mailboxes
    List(ListArgs),
    /// Check account credentials
    Check(CheckArgs),
    /// Synchronize Mailboxes
    Sync(SyncArgs),
    /// Backup mailboxes to local Maildir
    Backup(BackupArgs),
    /// Restore mailboxes from local Maildir
    Restore(RestoreArgs),
}
