#[test]
fn new_account_transaction_handles_commit_failures_on_every_platform() {
    use crate::{
        account_state,
        cli::{Action, Cli, Output},
        fsutil::test_faults::{Point, inject},
        store::{Account, Store},
    };
    for existing in [false, true] {
        let mut rollbacks = vec![
            None,
            Some(if existing {
                Point::BeforeCommit
            } else {
                Point::RollbackRemove
            }),
        ];
        #[cfg(unix)]
        if !existing {
            rollbacks.push(Some(Point::RollbackSync));
        }
        for rollback in rollbacks.drain(..) {
            let rollback_failure = rollback.is_some();
            let temporary = tempfile::tempdir().unwrap();
            let cli = Cli {
                data_dir: Some(temporary.path().join("store")),
                codex_home: Some(temporary.path().join("main")),
                codex_bin: None,
                stop_codex: false,
                command: Action::List(Output { json: true }),
            };
            let mut store = Store::open(&cli).unwrap();
            let registry = store.root.join("accounts.json");
            if existing {
                store.data.next_number = 42;
                store.save().unwrap();
            }
            let previous = crate::fsutil::optional_bytes(&registry)
                .unwrap()
                .map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).unwrap());
            let directory = crate::fsutil::private_tempdir(&store.root, "synthetic-").unwrap();
            let home = directory.path().to_owned();
            crate::fsutil::atomic_json(
                &home.join("auth.json"),
                &serde_json::json!({"synthetic": true}),
            )
            .unwrap();
            store.data.accounts.push(Account {
                number: 1,
                alias: None,
                home: home.clone(),
                managed: true,
                share_history: false,
                identity: None,
                enabled: true,
            });
            let points: Vec<_> = std::iter::once(Point::AfterCommit)
                .chain(rollback)
                .collect();
            let faults = inject(&registry, &points);
            let error = format!(
                "{:#}",
                account_state::commit_new_accounts(&store, vec![directory]).unwrap_err()
            );
            assert!(!faults.commits().is_empty());
            assert_eq!(home.join("auth.json").exists(), rollback_failure);
            #[cfg(unix)]
            if rollback == Some(Point::RollbackSync) {
                assert!(!registry.exists(), "registry was actually unlinked");
                assert!(error.contains("injected RollbackSync failure"));
            }
            if rollback_failure {
                assert!(error.contains(&home.display().to_string()));
            } else {
                let current = crate::fsutil::optional_bytes(&registry)
                    .unwrap()
                    .map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).unwrap());
                assert_eq!(current, previous);
            }
        }
    }
}

#[test]
fn failed_replacement_restores_exact_malformed_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let original = b" {\n\"partially_written\":\xff";
    std::fs::write(&path, original).unwrap();
    let mut transaction = super::Transaction::new();
    transaction
        .write(&path, &serde_json::json!({"replacement": true}))
        .unwrap();
    assert!(
        transaction
            .finish(Err(anyhow::anyhow!("injected failure after replacement")))
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn history_registry_commit_failure_preserves_only_preexisting_links() {
    use crate::{
        cli::{Action, Cli, Output},
        fsutil::test_faults::{Point, inject},
        store::{Account, Store},
    };
    let temp = tempfile::tempdir().unwrap();
    let cli = Cli {
        data_dir: Some(temp.path().join("data")),
        codex_home: Some(temp.path().join("main")),
        codex_bin: None,
        stop_codex: false,
        command: Action::List(Output { json: false }),
    };
    let mut store = Store::open(&cli).unwrap();
    let source = store.data.main_home.join("sessions");
    std::fs::create_dir_all(&source).unwrap();
    let home = temp.path().join("saved");
    std::fs::create_dir(&home).unwrap();
    std::os::unix::fs::symlink(&source, home.join("sessions")).unwrap();
    store.data.accounts.push(Account {
        number: 1,
        alias: None,
        home: home.clone(),
        managed: false,
        enabled: true,
        share_history: false,
        identity: None,
    });
    store.save().unwrap();
    let registry = store.root.join("accounts.json");
    let before = std::fs::read(&registry).unwrap();
    let fault = inject(&registry, &[Point::AfterCommit]);
    assert!(super::enable_history(&mut store, 1, false).is_err());
    assert!(!fault.commits().is_empty());
    assert_eq!(std::fs::read(registry).unwrap(), before);
    assert_eq!(std::fs::read_link(home.join("sessions")).unwrap(), source);
    assert_eq!(std::fs::read_dir(home).unwrap().count(), 1);
}
