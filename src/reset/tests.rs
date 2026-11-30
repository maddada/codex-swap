use super::*;

const NOW: i64 = 1_800_000_000;

fn credit(id: &str, expiry: Expiry) -> Credit {
    Credit {
        id: id.into(),
        expiry,
    }
}

fn example(left: f64) -> Snapshot {
    Snapshot {
        plan: Some("pro".into()),
        available_count: Some(2),
        detail_error: None,
        credits: Some(vec![
            credit("later", Expiry::Never),
            credit("first", Expiry::At(NOW + 2700)),
        ]),
        windows: vec![QuotaWindow {
            duration_minutes: Some(10080),
            remaining_percent: left,
            resets_at: Some(NOW + 86400),
        }],
        complete_window_list: true,
    }
}

#[test]
fn low_rule_is_opt_in_and_preserves_the_last_percent() {
    let policy = Policy::default();
    assert_eq!(policy.mode, Mode::Off);
    assert!(!policy.expiring);
    for remaining in [7.0, 1.1] {
        assert!(
            preview(&example(remaining), &policy, NOW)
                .credit_id
                .is_none()
        );
    }
    assert_eq!(
        preview(&example(1.0), &policy, NOW).credit_id.as_deref(),
        Some("first")
    );
    let only_empty = Policy {
        mode: Mode::Auto,
        threshold: 0,
        ..policy
    };
    assert!(preview(&example(0.1), &only_empty, NOW).credit_id.is_none());
    assert!(preview(&example(0.0), &only_empty, NOW).credit_id.is_some());
}

#[test]
fn expiry_is_independent_and_never_bypasses_the_threshold() {
    let policy = Policy {
        mode: Mode::Auto,
        low: false,
        expiring: true,
        threshold: 1,
    };
    let mut snapshot = example(7.0);
    let decision = preview(&snapshot, &policy, NOW);
    assert!(decision.credit_id.is_none());
    assert!(decision.message.contains("expires within 1h"));
    snapshot.windows[0].remaining_percent = 1.0;
    assert_eq!(
        preview(&snapshot, &policy, NOW).credit_id.as_deref(),
        Some("first")
    );
    snapshot.credits.as_mut().unwrap()[1].expiry = Expiry::At(NOW + 3601);
    assert!(preview(&snapshot, &policy, NOW).credit_id.is_none());
}

#[test]
fn auto_requires_a_covered_window_and_a_useful_recovery_gap() {
    let mut s = example(0.0);
    for recovery in [Some(NOW), Some(NOW + 1800), None] {
        s.windows[0].resets_at = recovery;
        assert!(preview(&s, &Policy::default(), NOW).credit_id.is_none());
    }
    s.windows[0].resets_at = Some(NOW + 1801);
    s.windows[0].duration_minutes = Some(300);
    assert!(preview(&s, &Policy::default(), NOW).credit_id.is_none());
    s.plan = Some("plus".into());
    assert!(preview(&s, &Policy::default(), NOW).credit_id.is_some());
    s.plan = None;
    assert!(preview(&s, &Policy::default(), NOW).credit_id.is_none());
}

#[test]
fn missing_and_expired_inventory_cannot_trigger() {
    let mut s = example(0.0);
    s.credits = Some(vec![credit("expired", Expiry::At(NOW))]);
    assert!(preview(&s, &Policy::default(), NOW).credit_id.is_none());
    s.credits = None;
    assert!(preview(&s, &Policy::default(), NOW).credit_id.is_none());
    s.credits = Some(vec![credit("ok", Expiry::Unknown)]);
    s.available_count = None;
    assert!(preview(&s, &Policy::default(), NOW).credit_id.is_none());
}

#[test]
fn uncertain_requests_keep_their_key_across_restarts_and_block_other_credits() {
    let temp = tempfile::tempdir().unwrap();
    let mut journal = transaction::Journal::load(temp.path(), "owner").unwrap();
    let mut s = example(0.0);
    let mut request = String::new();
    let failed = journal.attempt("first", &s, NOW, None, |_, key, before_post| {
        before_post()?;
        request = key.into();
        bail!("timeout")
    });
    assert!(failed.is_err());
    let mut journal = transaction::Journal::load(temp.path(), "owner").unwrap();
    assert!(
        journal
            .attempt("later", &s, NOW, None, |_, _, _| panic!())
            .is_err()
    );
    journal
        .attempt("first", &s, NOW, None, |id, key, before_post| {
            before_post()?;
            assert_eq!(id, "first");
            assert_eq!(key, request);
            Ok(Some(Outcome::AlreadyRedeemed))
        })
        .unwrap();
    let journal = transaction::Journal::load(temp.path(), "owner").unwrap();
    assert!(journal.awaiting_refresh(&s, NOW));
    s.credits.as_mut().unwrap().retain(|c| c.id != "first");
    s.windows[0].remaining_percent = 100.0;
    assert!(!journal.awaiting_refresh(&s, NOW));
}

#[test]
fn partial_inventory_does_not_resolve_an_ambiguous_timeout() {
    let temp = tempfile::tempdir().unwrap();
    let mut journal = transaction::Journal::load(temp.path(), "owner").unwrap();
    let mut s = example(0.0);
    assert!(
        journal
            .attempt("first", &s, NOW, None, |_, _, begin| {
                begin()?;
                bail!("timeout")
            })
            .is_err()
    );
    s.credits.as_mut().unwrap().pop();
    journal.reconcile(&s, NOW).unwrap();
    assert_eq!(journal.pending_id(), Some("first"));
    s.available_count = Some(1);
    journal.reconcile(&s, NOW).unwrap();
    assert!(journal.pending_id().is_none());
    assert!(journal.awaiting_refresh(&s, NOW));
}

#[test]
fn an_unconfirmed_record_with_no_stamped_windows_survives_until_reconciled() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("owner.json");
    fsutil::atomic_json(
        &path,
        &serde_json::json!({
            "lastCredit":"first", "unconfirmed":true, "depleted":[]
        }),
    )?;
    let mut j = transaction::Journal::load(dir.path(), "owner")?;
    let mut s = example(0.0);
    s.available_count = Some(0);
    j.reconcile(&s, NOW)?;
    assert!(
        j.awaiting_refresh(&s, NOW),
        "zero count contradicts available rows"
    );
    s.available_count = Some(2);
    j.reconcile(&s, NOW)?;
    assert!(
        journal_unresolved(&std::fs::read(&path)?)?,
        "old credit still present"
    );
    s.credits
        .as_mut()
        .unwrap()
        .retain(|credit| credit.id != "first");
    j.reconcile(&s, NOW)?;
    assert!(j.awaiting_refresh(&s, NOW), "truncated credit inventory");
    s.available_count = Some(1);
    s.complete_window_list = false;
    j.reconcile(&s, NOW)?;
    assert!(
        journal_unresolved(&std::fs::read(&path)?)?,
        "partial quota layout"
    );
    s.complete_window_list = true;
    j.reconcile(&s, NOW)?;
    assert!(!journal_unresolved(&std::fs::read(&path)?)?);
    assert!(!j.awaiting_refresh(&s, NOW));
    Ok(())
}

#[test]
fn concurrent_watcher_and_manual_spend_share_an_owner_lock() {
    let temp = tempfile::tempdir().unwrap();
    let held = transaction::lock(temp.path(), "owner").unwrap();
    assert!(transaction::lock(temp.path(), "owner").is_err());
    assert!(transaction::lock(temp.path(), "other").is_ok());
    drop(held);
    assert!(transaction::lock(temp.path(), "owner").is_ok());
}

#[test]
fn fresh_guard_declines_new_attempt_and_preserves_an_ambiguous_prior_attempt() {
    let temp = tempfile::tempdir().unwrap();
    let mut journal = transaction::Journal::load(temp.path(), "owner").unwrap();
    let s = example(1.0);
    let replenished = example(7.0);
    assert!(!same_windows(&s, &replenished));
    let mut still_low = example(0.8);
    still_low.windows[0].resets_at = Some(NOW + 86401);
    assert!(same_windows(&s, &still_low));
    let first = journal
        .attempt("first", &s, NOW, None, |_, _, _| {
            assert!(
                preview(&replenished, &Policy::default(), NOW)
                    .credit_id
                    .is_none()
            );
            Ok(None)
        })
        .unwrap();
    assert!(first.contains("No request sent"));
    assert!(
        journal
            .attempt("later", &s, NOW, None, |_, _, begin| {
                begin()?;
                bail!("timed out")
            })
            .is_err()
    );
    journal
        .attempt("later", &s, NOW, None, |_, _, _| Ok(None))
        .unwrap();
    assert!(
        journal
            .attempt("first", &s, NOW, None, |_, _, _| panic!())
            .is_err()
    );
}

#[test]
fn second_manual_redemption_waits_for_refreshed_quota() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = transaction::Journal::load(dir.path(), "owner").unwrap();
    let mut s = example(7.0);
    let first = journal
        .attempt("first", &s, NOW, None, |_, _, begin| {
            begin()?;
            Ok(Some(Outcome::Reset))
        })
        .unwrap();
    assert!(first.contains("One credit used (ID first)"));
    let waiting = journal
        .attempt("later", &s, NOW, None, |_, _, _| panic!())
        .unwrap();
    assert!(waiting.contains("Waiting for the quota"));
    s.credits.as_mut().unwrap().retain(|c| c.id != "first");
    s.windows[0].remaining_percent = 100.0;
    assert!(!journal.awaiting_refresh(&s, NOW));
}

fn saved_registration(root: &Path) -> (Cli, Account) {
    let cli = Cli {
        data_dir: Some(root.join("store")),
        codex_home: Some(root.join("main")),
        codex_bin: None,
        stop_codex: false,
        command: crate::cli::Action::List(crate::cli::Output { json: false }),
    };
    let first = Account {
        number: 1,
        alias: Some("work".into()),
        home: root.join("old-registration"),
        managed: true,
        share_history: false,
        identity: Some(auth::Identity {
            account_id: "workspace".into(),
            user_id: Some("member".into()),
            email: None,
            plan: Some("pro".into()),
            legacy_hint_unusable: false,
        }),
        enabled: true,
    };
    let mut store = Store::open(&cli).unwrap();
    store.data.accounts.push(first.clone());
    store.save().unwrap();
    (cli, first)
}

#[test]
fn revocation_cannot_succeed_while_a_credit_is_being_submitted() -> Result<()> {
    use crate::commands::{remove_from_store, set_enabled_in_store};
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (cli, first) = saved_registration(&root);
    let auto = Policy {
        mode: Mode::Auto,
        ..Policy::default()
    };
    save_policy(&cli, &first, &Policy::default(), &auto)?;
    let dir = state_directory(&cli)?;
    let held = transaction::lock(&dir, &owner_key(&first)?)?;
    let mut store = Store::open(&cli)?;
    let before = std::fs::read(store.root.join("accounts.json"))?;
    let policy = std::fs::read(store.root.join(POLICY_FILE))?;
    for err in [
        set_enabled_in_store(&mut store, first.clone(), false).err(),
        remove_from_store(&mut store, &first).err(),
    ] {
        assert!(fsutil::contended(
            &err.expect("in-flight redemption must block revocation")
        ));
    }
    assert_eq!(std::fs::read(store.root.join("accounts.json"))?, before);
    assert_eq!(std::fs::read(store.root.join(POLICY_FILE))?, policy);
    drop(held);
    set_enabled_in_store(&mut store, first.clone(), false)?;
    assert!(!store.resolve("work")?.enabled);
    remove_from_store(&mut store, &first)?;
    assert!(store.resolve("work").is_err());
    Ok(())
}

#[test]
fn sidecar_preserves_legacy_registry_and_binds_opt_in_to_registration() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (cli, first) = saved_registration(&root);
    let store = Store::open(&cli).unwrap();
    let registry = store.root.join("accounts.json");
    let sidecar = store.root.join(POLICY_FILE);
    let before = std::fs::read(&registry).unwrap();
    drop(store);
    let auto = Policy {
        mode: Mode::Auto,
        ..Policy::default()
    };
    save_policy(&cli, &first, &Policy::default(), &auto).unwrap();
    assert_eq!(load_policy(&cli, &first).unwrap(), auto);
    assert_eq!(std::fs::read(&registry).unwrap(), before);

    save_policy(&cli, &first, &auto, &Policy::default()).unwrap();
    let conflict = save_policy(&cli, &first, &auto, &auto).unwrap_err();
    assert_eq!(
        conflict.downcast_ref::<PolicyConflict>().unwrap().current,
        Policy::default()
    );
    assert_eq!(load_policy(&cli, &first).unwrap(), Policy::default());
    save_policy(&cli, &first, &Policy::default(), &auto).unwrap();

    // An unrelated malformed policy is preserved verbatim on someone else's
    // edit and is reported only for the affected account.
    let mut bad = first.clone();
    bad.number = 2;
    bad.alias = Some("other".into());
    bad.home = root.join("other");
    bad.identity.as_mut().unwrap().user_id = Some("other-member".into());
    let mut store = Store::open(&cli).unwrap();
    store.data.accounts.push(bad.clone());
    store.data.next_number = 3;
    store.save().unwrap();
    drop(store);
    let mut entries: Policies = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
    entries.insert(
        owner_key(&bad).unwrap(),
        serde_json::json!({"bad":"policy"}),
    );
    fsutil::atomic_json(&sidecar, &entries).unwrap();
    assert_eq!(accounts_to_watch(&cli).unwrap().len(), 2);
    assert!(load_policy(&cli, &bad).is_err());
    assert_eq!(load_policy(&cli, &first).unwrap(), auto);
    let mut store = Store::open(&cli).unwrap();
    forget_account(&store, &bad).unwrap();
    store.data.accounts.retain(|a| a.number != bad.number);
    store.save().unwrap();
    drop(store);

    // Simulate an older binary that rewrites only accounts.json: same owner,
    // slot and alias re-added with a newly created credential home.
    let mut store = Store::open(&cli).unwrap();
    let mut replacement = first.clone();
    replacement.home = root.join("new-registration");
    store.data.accounts[0] = replacement.clone();
    store.save().unwrap();
    drop(store);
    assert_eq!(load_policy(&cli, &replacement).unwrap().mode, Mode::Off);
    assert!(accounts_to_watch(&cli).unwrap().is_empty());
    assert!(save_policy(&cli, &first, &Policy::default(), &auto).is_err());

    save_policy(&cli, &replacement, &Policy::default(), &auto).unwrap();
    let store = Store::open(&cli).unwrap();
    forget_account(&store, &replacement).unwrap();
    drop(store);
    assert_eq!(load_policy(&cli, &replacement).unwrap(), Policy::default());
    std::fs::write(&sidecar, b"{corrupt").unwrap();
    assert!(load_policy(&cli, &replacement).is_err());
    assert!(accounts_to_watch(&cli).is_err());
    let store = Store::open(&cli).unwrap();
    assert_eq!(store.resolve("work").unwrap().number, 1);
    forget_account(&store, &replacement).unwrap();
}

#[test]
fn eta_revisions_and_missing_samples_do_not_release_a_spent_window() {
    let dir = tempfile::tempdir().unwrap();
    let mut j = transaction::Journal::load(dir.path(), "owner").unwrap();
    let mut s = example(0.0);
    j.attempt("first", &s, NOW, None, |_, _, begin| {
        begin()?;
        Ok(Some(Outcome::Reset))
    })
    .unwrap();
    s.credits.as_mut().unwrap().retain(|c| c.id != "first");
    for shift in [-121, 121, 604800] {
        s.windows[0].resets_at = Some(NOW + 86400 + shift);
        j.reconcile(&s, NOW).unwrap();
        assert!(j.awaiting_refresh(&s, NOW), "shift {shift}");
    }
    let prior = s.windows.pop().unwrap();
    j.reconcile(&s, NOW).unwrap();
    assert!(j.awaiting_refresh(&s, NOW));
    s.windows.push(prior);
    j.reconcile(&s, NOW + 86401).unwrap();
    assert!(!j.awaiting_refresh(&s, NOW + 86401));
}

#[test]
fn disappearing_five_hour_window_can_release_manual_and_auto_redemptions() -> Result<()> {
    let old_end = NOW + 18_000;
    for threshold in [None, Some(1)] {
        let dir = tempfile::tempdir()?;
        let mut journal = transaction::Journal::load(dir.path(), "owner")?;
        let mut old = example(99.0);
        old.plan = Some("plus".into());
        old.windows.push(QuotaWindow {
            duration_minutes: Some(300),
            remaining_percent: 0.0,
            resets_at: Some(old_end),
        });
        journal.attempt("first", &old, NOW, threshold, |_, _, begin| {
            begin()?;
            Ok(Some(Outcome::Reset))
        })?;
        let mut new = example(0.0); // Pro has only the weekly allowance.
        new.credits.as_mut().unwrap().retain(|c| c.id != "first");
        assert!(
            journal.awaiting_refresh(&new, old_end),
            "truncated inventory"
        );
        new.available_count = Some(1);
        new.complete_window_list = false;
        assert!(
            journal.awaiting_refresh(&new, old_end),
            "partial quota layout"
        );
        new.complete_window_list = true;
        assert!(
            journal.awaiting_refresh(&new, old_end - 1),
            "original period still current"
        );
        journal.reconcile(&new, old_end)?;
        let mut reopened = transaction::Journal::load(dir.path(), "owner")?;
        assert_eq!(
            reopened
                .preview(&new, &Policy::default(), old_end)
                .credit_id
                .as_deref(),
            Some("later")
        );
        reopened.attempt("later", &new, old_end, threshold, |_, _, begin| {
            begin()?;
            Ok(Some(Outcome::Reset))
        })?;
    }
    Ok(())
}

#[test]
fn legacy_window_without_deadline_waits_for_evidence_of_a_new_schedule() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("owner.json");
    fsutil::atomic_json(
        &path,
        &serde_json::json!({
            "lastCredit":"used", "depleted":[{"duration_minutes":300,"resets_at":null,"remaining_percent":0.0}]
        }),
    )?;
    let mut journal = transaction::Journal::load(dir.path(), "owner")?;
    let mut replacement = example(0.0);
    // Same plan can include 5h. An explicit weekly-only response must show
    // a new weekly period before abandoning the original window.
    replacement.plan = Some("plus".into());
    journal.reconcile(&replacement, NOW)?;
    let mut reopened = transaction::Journal::load(dir.path(), "owner")?;
    let old_end = NOW + 18_000;
    assert!(reopened.awaiting_refresh(&replacement, old_end));
    replacement.windows[0].resets_at = Some(old_end + 604_800);
    assert!(reopened.awaiting_refresh(&replacement, old_end - 1));
    reopened.reconcile(&replacement, old_end)?;
    assert!(!reopened.awaiting_refresh(&replacement, old_end));
    Ok(())
}

#[test]
fn failed_preflight_creates_no_pending_and_expiration_cannot_lock_other_credit() {
    let dir = tempfile::tempdir().unwrap();
    let mut j = transaction::Journal::load(dir.path(), "owner").unwrap();
    let s = example(0.0);
    let err = j
        .attempt("first", &s, NOW, None, |_, _, _| bail!("GET 503"))
        .unwrap_err();
    assert!(err.to_string().contains("no redemption request was sent"));
    assert!(j.pending_id().is_none());
    let mut j = transaction::Journal::load(dir.path(), "owner").unwrap();
    j.reconcile(&s, NOW + 2800).unwrap();
    j.attempt("later", &s, NOW + 2800, None, |_, _, begin| {
        begin()?;
        Ok(Some(Outcome::Reset))
    })
    .unwrap();
}

#[test]
fn a_new_earlier_credit_does_not_starve_the_previous_retry() {
    let dir = tempfile::tempdir().unwrap();
    let mut j = transaction::Journal::load(dir.path(), "owner").unwrap();
    let mut s = example(0.0);
    let mut key = String::new();
    assert!(
        j.attempt("later", &s, NOW, None, |_, k, begin| {
            key = k.to_owned();
            begin()?;
            bail!("POST timeout")
        })
        .is_err()
    );
    let policy = Policy {
        mode: Mode::Auto,
        ..Default::default()
    };
    let decision = j.preview(&s, &policy, NOW);
    assert_eq!(decision.credit_id.as_deref(), Some("later"));
    assert!(decision.message.contains("original request"));
    s.windows[0].remaining_percent = 7.0;
    assert!(
        decision_for(&s, &policy, NOW, j.pending_id())
            .credit_id
            .is_none()
    );
    s.windows[0].remaining_percent = 0.0;
    j.attempt("later", &s, NOW, None, |id, k, begin| {
        assert_eq!((id, k), ("later", key.as_str()));
        begin()?;
        Ok(Some(Outcome::AlreadyRedeemed))
    })
    .unwrap();
}

#[test]
fn expiry_notices_identify_each_coupon_even_when_natural_recovery_is_soon() {
    let policy = Policy {
        mode: Mode::Notify,
        expiring: true,
        ..Default::default()
    };
    let mut s = example(1.0);
    s.windows[0].resets_at = Some(NOW + 1200);
    s.credits = Some(vec![
        credit("A", Expiry::At(NOW + 3601)),
        credit("B", Expiry::At(NOW + 3610)),
    ]);
    let early = preview(&s, &policy, NOW);
    let first = preview(&s, &policy, NOW + 1);
    let both = preview(&s, &policy, NOW + 10);
    assert!(!early.message.contains("within 1h"));
    assert!(first.message.contains("Credit A") && !first.message.contains("Credit B"));
    assert!(both.message.contains("Credit A") && both.message.contains("Credit B"));
    assert!(both.message.contains("30m") && both.credit_id.is_none());
}

#[test]
fn recovery_tracks_depleted_trigger_windows_and_preserves_a_stale_trigger() {
    let dir = tempfile::tempdir().unwrap();
    let mut j = transaction::Journal::load(dir.path(), "owner").unwrap();
    let mut s = example(99.0);
    s.plan = Some("plus".to_owned());
    s.windows.push(QuotaWindow {
        duration_minutes: Some(300),
        remaining_percent: 0.0,
        resets_at: Some(NOW + 10800),
    });
    j.attempt("first", &s, NOW, None, |_, _, begin| {
        begin()?;
        Ok(Some(Outcome::Reset))
    })
    .unwrap();
    s.credits.as_mut().unwrap().retain(|c| c.id != "first");
    s.windows[0].remaining_percent = 100.0;
    let before = std::fs::read(dir.path().join("owner.json")).unwrap();
    let preview = j.preview(&s, &Policy::default(), NOW);
    assert!(preview.credit_id.is_none() && preview.message.contains("Waiting for the quota"));
    assert_eq!(
        std::fs::read(dir.path().join("owner.json")).unwrap(),
        before
    );
    j.reconcile(&s, NOW).unwrap();
    assert!(j.awaiting_refresh(&s, NOW));

    s.windows[0].remaining_percent = 98.0;
    s.windows[1].remaining_percent = 100.0;
    j.reconcile(&s, NOW + 1).unwrap();
    s.windows[1].remaining_percent = 0.0;
    assert_eq!(
        j.preview(&s, &Policy::default(), NOW + 2)
            .credit_id
            .as_deref(),
        Some("later")
    );
}

#[test]
fn a_manual_reset_above_the_low_threshold_can_observe_a_refill_in_one_window() {
    let dir = tempfile::tempdir().unwrap();
    let mut j = transaction::Journal::load(dir.path(), "owner").unwrap();
    let mut s = example(65.0);
    s.plan = Some("plus".into());
    s.windows.push(QuotaWindow {
        duration_minutes: Some(300),
        remaining_percent: 10.0,
        resets_at: Some(NOW + 10800),
    });
    j.attempt("first", &s, NOW, None, |_, _, begin| {
        begin()?;
        Ok(Some(Outcome::Reset))
    })
    .unwrap();
    s.credits.as_mut().unwrap().retain(|c| c.id != "first");
    s.windows[0].remaining_percent = 64.0;
    assert!(j.awaiting_refresh(&s, NOW));
    s.windows[1].remaining_percent = 90.0;
    j.reconcile(&s, NOW + 1).unwrap();
    assert!(!j.awaiting_refresh(&s, NOW + 1));
}

#[test]
fn exhausted_only_fences_the_depleted_window_not_a_second_window_at_one_percent() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = transaction::Journal::load(dir.path(), "owner").unwrap();
    let mut s = example(1.0);
    s.plan = Some("plus".into());
    s.windows.push(QuotaWindow {
        duration_minutes: Some(300),
        remaining_percent: 0.0,
        resets_at: Some(NOW + 10800),
    });
    journal
        .attempt("first", &s, NOW, Some(0), |_, _, begin| {
            begin()?;
            Ok(Some(Outcome::Reset))
        })
        .unwrap();
    s.credits.as_mut().unwrap().retain(|c| c.id != "first");
    s.windows[1].remaining_percent = 100.0;
    journal.reconcile(&s, NOW + 1).unwrap();
    s.windows[1].remaining_percent = 0.0;
    let policy = Policy {
        threshold: 0,
        ..Default::default()
    };
    assert_eq!(
        journal.preview(&s, &policy, NOW + 2).credit_id.as_deref(),
        Some("later")
    );
}
