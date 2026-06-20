mod cli;
mod config;
mod maildir;
mod session_manager;
mod store;

use std::sync::{Arc, Mutex};

use clap::Parser;
use indicatif::MultiProgress;
use owo_colors::OwoColorize;
use tracing_log::AsTrace;

use cli::{Cli, Command};
use config::Config;
use maildir::MaildirStore;
use session_manager::{sync_stores, ImapStore};
use store::EmailStore;

fn set_error(had_error: &Arc<Mutex<bool>>) {
    if let Ok(mut guard) = had_error.lock() {
        *guard = true;
    }
}

fn print_banner() {
    let banner = r#"
___________.___ ___________ _____    
\_   _____/|   |\__    ___//  _  \   
 |    __)_ |   |  |    |  /  /_\  \  
 |        \|   |  |    | /    |    \ 
/_______  /|___|  |____| \____|__  / 
        \/                       \/  
"#;
    println!("{}", banner.cyan().bold());
    let version = env!("CARGO_PKG_VERSION");
    println!("{}", format!("        EITA MailSync v{version}").bright_magenta().bold());
    println!();
}

fn main() -> anyhow::Result<()> {
    print_banner();

    let cli = Cli::parse();

    let timer = time::format_description::parse(
        "[year]-[month padding:zero]-[day padding:zero] [hour]:[minute]:[second]",
    )
    .expect("Cataplum");
    let time_offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    let timer = tracing_subscriber::fmt::time::OffsetTime::new(time_offset, timer);
    let subscriber = tracing_subscriber::fmt()
        .compact()
        .with_file(false)
        .with_line_number(false)
        .with_thread_ids(false)
        .with_target(false)
        .with_level(true)
        .with_timer(timer)
        .with_max_level(cli.verbose.log_level_filter().as_trace())
        .finish();
    tracing::subscriber::set_global_default(subscriber)?;

    let config: Config = Config::new(cli.config)?;
    let total_accounts = config.accounts.len();

    let threads = cli.threads.unwrap_or(config.threads);
    let multi = Arc::new(MultiProgress::new());
    let output_lock = Arc::new(Mutex::new(()));

    let had_error = Arc::new(Mutex::new(false));

    match &cli.command {
        Command::List(list_args) => {
            let list_from_dest = list_args.from_dest;

            for (i, account) in config.accounts.iter().enumerate() {
                let (side_label, creds, include, exclude) = if list_from_dest {
                    (
                        "dest",
                        &account.dst,
                        vec!["*".to_string()],
                        vec![],
                    )
                } else {
                    (
                        "src",
                        &account.src,
                        account
                            .src
                            .include
                            .as_ref()
                            .unwrap_or(&"*".to_owned())
                            .split(',')
                            .map(|s| s.trim().to_owned())
                            .collect(),
                        account
                            .src
                            .exclude
                            .as_ref()
                            .unwrap_or(&"".to_owned())
                            .split(',')
                            .map(|s| s.trim().to_owned())
                            .collect(),
                    )
                };

                tracing::info!(
                    "⏳ Processing account {}/{}: {} → {}",
                    i + 1,
                    total_accounts,
                    account.src.user,
                    account.dst.user
                );

                let mut store = match ImapStore::from_config(creds, include, exclude) {
                    Ok(sm) => sm,
                    Err(e) => {
                        tracing::error!(
                            "🚨 Failed to connect account {} → {}: {}",
                            account.src.user,
                            account.dst.user,
                            e
                        );
                        set_error(&had_error);
                        continue;
                    }
                };

                tracing::info!("Listing all `{side_label}` mailboxes for {}:", creds.user);
                match store.list_mailboxes() {
                    Ok(mailboxes) => {
                        for mailbox in mailboxes {
                            tracing::info!("> {}", mailbox);
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            "🚨 Error listing mailboxes for {}: {}",
                            creds.user,
                            e
                        );
                        set_error(&had_error);
                    }
                }

                if let Err(e) = store.logout() {
                    tracing::error!("🚨 Error during logout for {}: {}", creds.user, e);
                }
            }
        }
        Command::Check(check_args) => {
            if !check_args.from_source && !check_args.from_dest {
                anyhow::bail!("check requires either --from-source or --from-dest");
            }
            let check_from_dest = check_args.from_dest;

            for account in &config.accounts {
                let (side_label, creds) = if check_from_dest {
                    ("dest", &account.dst)
                } else {
                    ("src", &account.src)
                };

                match ImapStore::from_config(creds, vec!["*".to_string()], vec![]) {
                    Ok(store) => {
                        tracing::info!(
                            "✅ [{}] Account {}@{}: OK",
                            side_label,
                            creds.user,
                            creds.host
                        );
                        if let Err(e) = store.logout() {
                            tracing::debug!("Logout error for {}: {}", creds.user, e);
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            "🚨 [{}] Account {}@{}: FAILED — {}",
                            side_label,
                            creds.user,
                            creds.host,
                            e
                        );
                        set_error(&had_error);
                    }
                }
            }
        }
        Command::Sync(args) => {
            let dry_run = args.dry_run;
            let folder_map = config.folder_map.clone();

            let (permit_tx, permit_rx) = std::sync::mpsc::channel::<()>();
            for _ in 0..threads {
                let _ = permit_tx.send(());
            }
            let permit_tx = Arc::new(Mutex::new(permit_tx));
            let permit_rx = Arc::new(Mutex::new(permit_rx));

            std::thread::scope(|s| {
                for (i, account) in config.accounts.iter().enumerate() {
                    let _permit = match permit_rx.lock().unwrap().recv() {
                        Ok(p) => p,
                        Err(_) => {
                            let _ = multi.println(format!(
                                "🚨 Channel closed, skipping account {}/{}: {} → {}",
                                i + 1,
                                total_accounts,
                                account.src.user,
                                account.dst.user
                            ));
                            set_error(&had_error);
                            continue;
                        }
                    };

                    let permit_tx = Arc::clone(&permit_tx);
                    let multi = Arc::clone(&multi);
                    let had_error = Arc::clone(&had_error);
                    let folder_map = folder_map.clone();
                    let output_lock = Arc::clone(&output_lock);

                    s.spawn(move || {
                        let account_label = format!("{} → {}", account.src.user, account.dst.user);

                        let src_include = account
                            .src
                            .include
                            .as_ref()
                            .unwrap_or(&"*".to_owned())
                            .split(',')
                            .map(|s| s.trim().to_owned())
                            .collect();
                        let src_exclude = account
                            .src
                            .exclude
                            .as_ref()
                            .unwrap_or(&"".to_owned())
                            .split(',')
                            .map(|s| s.trim().to_owned())
                            .collect();

                        let mut src_store = match ImapStore::from_config(&account.src, src_include, src_exclude) {
                            Ok(sm) => sm,
                            Err(e) => {
                                let _ = multi.println(format!(
                                    "🚨 Failed to connect source account {}: {}",
                                    account_label, e
                                ));
                                set_error(&had_error);
                                let _ = permit_tx.lock().unwrap().send(());
                                return;
                            }
                        };

                        let mut dst_store = match ImapStore::from_config(&account.dst, vec!["*".to_string()], vec![]) {
                            Ok(sm) => sm,
                            Err(e) => {
                                let _ = multi.println(format!(
                                    "🚨 Failed to connect destination account {}: {}",
                                    account_label, e
                                ));
                                set_error(&had_error);
                                let _ = permit_tx.lock().unwrap().send(());
                                return;
                            }
                        };

                        let result = sync_stores(
                            &mut src_store,
                            &mut dst_store,
                            &folder_map,
                            dry_run,
                            &account.src.user,
                            &multi,
                        );

                        if let Err(e) = src_store.logout() {
                            tracing::error!(
                                "🚨 Error during source logout for {}: {}",
                                account.src.user, e
                            );
                        }
                        if let Err(e) = dst_store.logout() {
                            tracing::error!(
                                "🚨 Error during destination logout for {}: {}",
                                account.dst.user, e
                            );
                        }

                        let _guard = output_lock.lock().unwrap();
                        let _ = multi.println(format!(
                            "⏳ Processing account {}/{}: {}",
                            i + 1,
                            total_accounts,
                            account_label
                        ));

                        match result {
                            Ok((report, duration)) => {
                                for mbox_report in &report.mailboxes {
                                    for line in mbox_report.to_lines() {
                                        let _ = multi.println(line);
                                    }
                                }
                                for line in report.to_lines(
                                    &account_label,
                                    indicatif::HumanDuration(duration),
                                    dry_run,
                                ) {
                                    let _ = multi.println(line);
                                }
                            }
                            Err(e) => {
                                let _ = multi.println(format!(
                                    "🚨 Error processing account {}: {}",
                                    account_label, e
                                ));
                                set_error(&had_error);
                            }
                        }
                        drop(_guard);

                        let _ = permit_tx.lock().unwrap().send(());
                    });
                }
            });
        }
        Command::Backup(args) => {
            if !args.from_source && !args.from_dest {
                anyhow::bail!("backup requires either --from-source or --from-dest");
            }
            if args.from_source && args.from_dest {
                anyhow::bail!("backup requires only one of --from-source or --from-dest");
            }

            let dry_run = args.dry_run;
            let folder_map = config.folder_map.clone();
            let base_dir = args.dir.clone();

            let (permit_tx, permit_rx) = std::sync::mpsc::channel::<()>();
            for _ in 0..threads {
                let _ = permit_tx.send(());
            }
            let permit_tx = Arc::new(Mutex::new(permit_tx));
            let permit_rx = Arc::new(Mutex::new(permit_rx));

            std::thread::scope(|s| {
                for (i, account) in config.accounts.iter().enumerate() {
                    let _permit = match permit_rx.lock().unwrap().recv() {
                        Ok(p) => p,
                        Err(_) => {
                            let _ = multi.println(format!(
                                "🚨 Channel closed, skipping account {}/{}: {}",
                                i + 1,
                                total_accounts,
                                account.src.user
                            ));
                            set_error(&had_error);
                            continue;
                        }
                    };

                    let permit_tx = Arc::clone(&permit_tx);
                    let multi = Arc::clone(&multi);
                    let had_error = Arc::clone(&had_error);
                    let folder_map = folder_map.clone();
                    let base_dir = base_dir.clone();
                    let output_lock = Arc::clone(&output_lock);

                    s.spawn(move || {
                        let account_dir = base_dir.join(sanitize_dir_name(&account.src.user));

                        let (mut imap_store, label) = if args.from_source {
                            let include = account
                                .src
                                .include
                                .as_ref()
                                .unwrap_or(&"*".to_owned())
                                .split(',')
                                .map(|s| s.trim().to_owned())
                                .collect();
                            let exclude = account
                                .src
                                .exclude
                                .as_ref()
                                .unwrap_or(&"".to_owned())
                                .split(',')
                                .map(|s| s.trim().to_owned())
                                .collect();
                            let store = match ImapStore::from_config(&account.src, include, exclude) {
                                Ok(s) => s,
                                Err(e) => {
                                    let _ = multi.println(format!(
                                        "🚨 Failed to connect source {}: {}",
                                        account.src.user, e
                                    ));
                                    set_error(&had_error);
                                    let _ = permit_tx.lock().unwrap().send(());
                                    return;
                                }
                            };
                            (store, account.src.user.clone())
                        } else {
                            let store = match ImapStore::from_config(&account.dst, vec!["*".to_string()], vec![]) {
                                Ok(s) => s,
                                Err(e) => {
                                    let _ = multi.println(format!(
                                        "🚨 Failed to connect destination {}: {}",
                                        account.dst.user, e
                                    ));
                                    set_error(&had_error);
                                    let _ = permit_tx.lock().unwrap().send(());
                                    return;
                                }
                            };
                            (store, account.dst.user.clone())
                        };

                        let mut maildir_store = MaildirStore::new(account_dir);

                        let result = sync_stores(
                            &mut imap_store,
                            &mut maildir_store,
                            &folder_map,
                            dry_run,
                            &label,
                            &multi,
                        );

                        if let Err(e) = imap_store.logout() {
                            tracing::error!(
                                "🚨 Error during logout for {}: {}",
                                label, e
                            );
                        }

                        let _guard = output_lock.lock().unwrap();
                        let _ = multi.println(format!(
                            "⏳ Processing account {}/{}: backup {label}",
                            i + 1,
                            total_accounts,
                        ));

                        match result {
                            Ok((report, duration)) => {
                                for mbox_report in &report.mailboxes {
                                    for line in mbox_report.to_lines() {
                                        let _ = multi.println(line);
                                    }
                                }
                                for line in report.to_lines(
                                    &label,
                                    indicatif::HumanDuration(duration),
                                    dry_run,
                                ) {
                                    let _ = multi.println(line);
                                }
                            }
                            Err(e) => {
                                let _ = multi.println(format!(
                                    "🚨 Error backing up account {}: {}",
                                    label, e
                                ));
                                set_error(&had_error);
                            }
                        }
                        drop(_guard);

                        let _ = permit_tx.lock().unwrap().send(());
                    });
                }
            });
        }
        Command::Restore(args) => {
            if !args.to_source && !args.to_dest {
                anyhow::bail!("restore requires either --to-source or --to-dest");
            }
            if args.to_source && args.to_dest {
                anyhow::bail!("restore requires only one of --to-source or --to-dest");
            }

            let dry_run = args.dry_run;
            let folder_map = config.folder_map.clone();
            let base_dir = args.dir.clone();

            let (permit_tx, permit_rx) = std::sync::mpsc::channel::<()>();
            for _ in 0..threads {
                let _ = permit_tx.send(());
            }
            let permit_tx = Arc::new(Mutex::new(permit_tx));
            let permit_rx = Arc::new(Mutex::new(permit_rx));

            std::thread::scope(|s| {
                for (i, account) in config.accounts.iter().enumerate() {
                    let _permit = match permit_rx.lock().unwrap().recv() {
                        Ok(p) => p,
                        Err(_) => {
                            let _ = multi.println(format!(
                                "🚨 Channel closed, skipping account {}/{}: {}",
                                i + 1,
                                total_accounts,
                                account.dst.user
                            ));
                            set_error(&had_error);
                            continue;
                        }
                    };

                    let permit_tx = Arc::clone(&permit_tx);
                    let multi = Arc::clone(&multi);
                    let had_error = Arc::clone(&had_error);
                    let folder_map = folder_map.clone();
                    let base_dir = base_dir.clone();
                    let output_lock = Arc::clone(&output_lock);

                    s.spawn(move || {
                        let account_dir = base_dir.join(sanitize_dir_name(&account.src.user));

                        let mut maildir_store = MaildirStore::new(account_dir);

                        let (mut imap_store, label) = if args.to_source {
                            let include = account
                                .src
                                .include
                                .as_ref()
                                .unwrap_or(&"*".to_owned())
                                .split(',')
                                .map(|s| s.trim().to_owned())
                                .collect();
                            let exclude = account
                                .src
                                .exclude
                                .as_ref()
                                .unwrap_or(&"".to_owned())
                                .split(',')
                                .map(|s| s.trim().to_owned())
                                .collect();
                            let store = match ImapStore::from_config(&account.src, include, exclude) {
                                Ok(s) => s,
                                Err(e) => {
                                    let _ = multi.println(format!(
                                        "🚨 Failed to connect source {}: {}",
                                        account.src.user, e
                                    ));
                                    set_error(&had_error);
                                    let _ = permit_tx.lock().unwrap().send(());
                                    return;
                                }
                            };
                            (store, account.src.user.clone())
                        } else {
                            let store = match ImapStore::from_config(&account.dst, vec!["*".to_string()], vec![]) {
                                Ok(s) => s,
                                Err(e) => {
                                    let _ = multi.println(format!(
                                        "🚨 Failed to connect destination {}: {}",
                                        account.dst.user, e
                                    ));
                                    set_error(&had_error);
                                    let _ = permit_tx.lock().unwrap().send(());
                                    return;
                                }
                            };
                            (store, account.dst.user.clone())
                        };

                        let result = sync_stores(
                            &mut maildir_store,
                            &mut imap_store,
                            &folder_map,
                            dry_run,
                            &label,
                            &multi,
                        );

                        if let Err(e) = imap_store.logout() {
                            tracing::error!(
                                "🚨 Error during logout for {}: {}",
                                label, e
                            );
                        }

                        let _guard = output_lock.lock().unwrap();
                        let _ = multi.println(format!(
                            "⏳ Processing account {}/{}: restore {label}",
                            i + 1,
                            total_accounts,
                        ));

                        match result {
                            Ok((report, duration)) => {
                                for mbox_report in &report.mailboxes {
                                    for line in mbox_report.to_lines() {
                                        let _ = multi.println(line);
                                    }
                                }
                                for line in report.to_lines(
                                    &label,
                                    indicatif::HumanDuration(duration),
                                    dry_run,
                                ) {
                                    let _ = multi.println(line);
                                }
                            }
                            Err(e) => {
                                let _ = multi.println(format!(
                                    "🚨 Error restoring account {}: {}",
                                    label, e
                                ));
                                set_error(&had_error);
                            }
                        }
                        drop(_guard);

                        let _ = permit_tx.lock().unwrap().send(());
                    });
                }
            });
        }
    }

    if let Ok(flag) = had_error.lock() {
        if *flag {
            anyhow::bail!("One or more accounts failed. Check the logs above.");
        }
    }

    Ok(())
}

fn sanitize_dir_name(name: &str) -> String {
    name.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_")
}
