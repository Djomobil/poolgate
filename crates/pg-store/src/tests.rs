use std::path::PathBuf;

use pg_core::api::{GroupBy, Metric, UsageRow};
use pg_core::{
    Account, AccountKind, AccountStatus, ApiKeyConfig, ApiVendor, AuthScheme, CostSource, Credentials, DeviceKey,
    PriceRule, Provider, QuotaState, QuotaWindow, RequestRecord, SpendReading, Usage,
};

use crate::{Error, MasterKey, Store};

fn key(byte: u8) -> MasterKey {
    MasterKey::from_bytes([byte; 32])
}

fn store() -> Store {
    match Store::open_in_memory(key(7)) {
        Ok(s) => s,
        Err(e) => panic!("open_in_memory: {e}"),
    }
}

/// A fresh directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let mut tag = [0u8; 8];
        rand::fill(&mut tag[..]);
        let path = std::env::temp_dir().join(format!("pg-store-test-{}", hex::encode(tag)));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn account(id: &str, uuid: &str) -> Account {
    Account {
        id: id.into(),
        name: format!("name-{id}"),
        email: Some(format!("{id}@example.test")),
        account_uuid: uuid.into(),
        org_uuid: Some("org-1".into()),
        org_name: None,
        tier: Some("default_claude_max_20x".into()),
        pools: vec!["default".into(), "team".into()],
        priority: 2,
        enabled: true,
        status: AccountStatus::Ready,
        quota: QuotaState::default(),
        token_expires_at: Some(5000),
        created_at: 1000,
        last_used_at: None,
        refresh_expires_at: Some(1000 + 30 * 86_400),
        refresh_expiry_assumed: true,
        refusal: None,
        last_probe: None,
        provider: Provider::Anthropic,
        kind: AccountKind::Oauth,
        api: None,
        spend: None,
    }
}

fn creds(tag: &str) -> Credentials {
    Credentials {
        access_token: format!("sk-access-{tag}-SECRETVALUE"),
        refresh_token: format!("sk-refresh-{tag}-SECRETVALUE"),
        expires_at: 5000,
        scopes: vec!["user:inference".into()],
    }
}

fn device_key(id: &str) -> DeviceKey {
    DeviceKey {
        id: id.into(),
        name: format!("laptop-{id}"),
        owner: Some("alice".into()),
        route: vec!["team".into(), "default".into()],
        enabled: true,
        created_at: 100,
        last_used_at: None,
        allow_paid: false,
        paid_daily_cap_micros: None,
        allowed_sources: Vec::new(),
        max_in_flight: None,
        requests_per_minute: None,
        tokens_per_day: None,
    }
}

fn raw_blob(store: &Store, account_id: &str) -> Vec<u8> {
    store.lock().query_row("SELECT sealed FROM credentials WHERE account_id = ?1", [account_id], |r| r.get(0)).unwrap()
}

#[test]
fn account_round_trip() {
    let s = store();
    let mut a = account("a1", "uuid-1");
    s.insert_account(&a, &creds("a1")).unwrap();
    assert_eq!(s.get_account("a1").unwrap(), a);
    assert_eq!(s.find_account_by_uuid("uuid-1").unwrap(), Some(a.clone()));
    assert_eq!(s.find_account_by_uuid("uuid-x").unwrap(), None);
    assert_eq!(s.list_accounts().unwrap(), vec![a.clone()]);

    a.name = "renamed".into();
    a.pools = vec!["other".into()];
    a.enabled = false;
    a.status = AccountStatus::NeedsLogin;
    a.last_used_at = Some(1234);
    a.quota.blocked_until = Some(99);
    a.token_expires_at = Some(1);
    s.update_account(&a).unwrap();
    let stored = s.get_account("a1").unwrap();
    assert_eq!(stored.name, "renamed");
    assert_eq!(stored.pools, vec!["other".to_string()]);
    assert!(!stored.enabled);
    assert_eq!(stored.status, AccountStatus::NeedsLogin);
    assert_eq!(stored.last_used_at, Some(1234));
    // Quota and token expiry are not written by update_account.
    assert_eq!(stored.quota, QuotaState::default());
    assert_eq!(stored.token_expires_at, Some(5000));

    let mut quota = QuotaState {
        five_hour: QuotaWindow { utilization: Some(0.5), resets_at: Some(77), status: Some("allowed".into()) },
        ..Default::default()
    };
    quota.model_blocked_until.insert("opus".into(), 88);
    s.save_quota("a1", &quota).unwrap();
    assert_eq!(s.get_account("a1").unwrap().quota, quota);
}

#[test]
fn duplicate_account_uuid_is_conflict() {
    let s = store();
    s.insert_account(&account("a1", "uuid-1"), &creds("a1")).unwrap();
    assert!(matches!(s.insert_account(&account("a2", "uuid-1"), &creds("a2")), Err(Error::Conflict(_))));
    assert!(matches!(s.insert_account(&account("a1", "uuid-2"), &creds("a1")), Err(Error::Conflict(_))));
    s.insert_account(&account("a2", "uuid-2"), &creds("a2")).unwrap();
    let mut moved = account("a2", "uuid-1");
    moved.name = "x".into();
    assert!(matches!(s.update_account(&moved), Err(Error::Conflict(_))));
    assert_eq!(s.list_accounts().unwrap().len(), 2);
}

#[test]
fn not_found_paths() {
    let s = store();
    assert!(matches!(s.get_account("nope"), Err(Error::NotFound)));
    assert!(matches!(s.update_account(&account("nope", "u")), Err(Error::NotFound)));
    assert!(matches!(s.save_quota("nope", &QuotaState::default()), Err(Error::NotFound)));
    assert!(matches!(s.delete_account("nope"), Err(Error::NotFound)));
    assert!(matches!(s.load_credentials("nope"), Err(Error::NotFound)));
    assert!(matches!(s.save_credentials("nope", &creds("x")), Err(Error::NotFound)));
    assert!(matches!(s.get_key("nope"), Err(Error::NotFound)));
    assert_eq!(s.get_key_with_hash("nope").unwrap(), None);
    assert!(matches!(s.update_key(&device_key("nope")), Err(Error::NotFound)));
    assert!(matches!(s.set_key_secret("nope", "h"), Err(Error::NotFound)));
    assert!(matches!(s.touch_key("nope", 1), Err(Error::NotFound)));
    assert!(matches!(s.delete_key("nope"), Err(Error::NotFound)));
}

#[test]
fn credentials_are_sealed() {
    let s = store();
    s.insert_account(&account("a1", "uuid-1"), &creds("a1")).unwrap();
    assert_eq!(s.load_credentials("a1").unwrap(), creds("a1"));

    let blob = raw_blob(&s, "a1");
    let needle = b"SECRETVALUE";
    assert!(!blob.windows(needle.len()).any(|w| w == needle));

    let mut refreshed = creds("a1-new");
    refreshed.expires_at = 9000;
    s.save_credentials("a1", &refreshed).unwrap();
    assert_eq!(s.load_credentials("a1").unwrap(), refreshed);
    assert_eq!(s.get_account("a1").unwrap().token_expires_at, Some(9000));
    assert_ne!(raw_blob(&s, "a1"), blob);

    // Two seals of the same value differ: the nonce is fresh.
    s.save_credentials("a1", &refreshed).unwrap();
    let again = raw_blob(&s, "a1");
    s.save_credentials("a1", &refreshed).unwrap();
    assert_ne!(raw_blob(&s, "a1"), again);
}

#[test]
fn wrong_key_does_not_unseal() {
    let dir = TempDir::new();
    let path = dir.0.join("db.sqlite");
    {
        let s = Store::open(&path, key(1)).unwrap();
        s.insert_account(&account("a1", "uuid-1"), &creds("a1")).unwrap();
    }
    let s = Store::open(&path, key(2)).unwrap();
    assert!(matches!(s.load_credentials("a1"), Err(Error::Unseal)));
    drop(s);
}

#[test]
fn tampered_blob_does_not_unseal() {
    let s = store();
    s.insert_account(&account("a1", "uuid-1"), &creds("a1")).unwrap();
    let mut blob = raw_blob(&s, "a1");
    let last = blob.len() - 1;
    blob[last] ^= 0x01;
    s.lock().execute("UPDATE credentials SET sealed = ?1 WHERE account_id = 'a1'", [&blob]).unwrap();
    assert!(matches!(s.load_credentials("a1"), Err(Error::Unseal)));

    s.lock().execute("UPDATE credentials SET sealed = x'0102' WHERE account_id = 'a1'", []).unwrap();
    assert!(matches!(s.load_credentials("a1"), Err(Error::Unseal)));
}

#[test]
fn swapped_blobs_do_not_unseal() {
    let s = store();
    s.insert_account(&account("a1", "uuid-1"), &creds("a1")).unwrap();
    s.insert_account(&account("a2", "uuid-2"), &creds("a2")).unwrap();
    let b1 = raw_blob(&s, "a1");
    let b2 = raw_blob(&s, "a2");
    {
        let conn = s.lock();
        conn.execute("UPDATE credentials SET sealed = ?1 WHERE account_id = 'a1'", [&b2]).unwrap();
        conn.execute("UPDATE credentials SET sealed = ?1 WHERE account_id = 'a2'", [&b1]).unwrap();
    }
    assert!(matches!(s.load_credentials("a1"), Err(Error::Unseal)));
    assert!(matches!(s.load_credentials("a2"), Err(Error::Unseal)));
}

#[test]
fn deleting_account_deletes_credentials() {
    let s = store();
    s.insert_account(&account("a1", "uuid-1"), &creds("a1")).unwrap();
    s.delete_account("a1").unwrap();
    let count: i64 = s.lock().query_row("SELECT COUNT(*) FROM credentials", [], |r| r.get(0)).unwrap();
    assert_eq!(count, 0);
    assert!(matches!(s.get_account("a1"), Err(Error::NotFound)));
}

#[test]
fn key_round_trip() {
    let s = store();
    let mut k = device_key("k1");
    s.insert_key(&k, "hash-1").unwrap();
    assert!(matches!(s.insert_key(&k, "hash-2"), Err(Error::Conflict(_))));
    assert_eq!(s.get_key("k1").unwrap(), k);
    assert_eq!(s.get_key_with_hash("k1").unwrap(), Some((k.clone(), "hash-1".to_string())));

    k.name = "renamed".into();
    k.owner = None;
    k.route = vec!["solo".into()];
    k.enabled = false;
    s.update_key(&k).unwrap();
    assert_eq!(s.get_key_with_hash("k1").unwrap(), Some((k.clone(), "hash-1".to_string())));

    s.set_key_secret("k1", "hash-3").unwrap();
    s.touch_key("k1", 4242).unwrap();
    let (stored, hash) = s.get_key_with_hash("k1").unwrap().unwrap();
    assert_eq!(hash, "hash-3");
    assert_eq!(stored.last_used_at, Some(4242));
    // A stale snapshot does not move last_used_at back.
    s.update_key(&k).unwrap();
    assert_eq!(s.get_key("k1").unwrap().last_used_at, Some(4242));

    s.insert_key(&device_key("k0"), "h").unwrap();
    assert_eq!(s.list_keys().unwrap().len(), 2);
    s.delete_key("k1").unwrap();
    assert_eq!(s.list_keys().unwrap().iter().map(|k| k.id.as_str()).collect::<Vec<_>>(), vec!["k0"]);
}

#[test]
fn settings() {
    let s = store();
    assert_eq!(s.get_setting("public_url").unwrap(), None);
    s.set_setting("public_url", "http://a").unwrap();
    s.set_setting("public_url", "http://b").unwrap();
    assert_eq!(s.get_setting("public_url").unwrap().as_deref(), Some("http://b"));
}

#[test]
fn master_key_create_reload_corrupt() {
    let dir = TempDir::new();
    let path = dir.0.join("master.key");
    let created = MasterKey::load_or_create(&path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.trim().len(), 64);
    let reloaded = MasterKey::load_or_create(&path).unwrap();
    assert_eq!(created.bytes(), reloaded.bytes());

    let bad = dir.0.join("bad.key");
    std::fs::write(&bad, "abcd").unwrap();
    assert!(matches!(MasterKey::load_or_create(&bad), Err(Error::Corrupt(_))));
    assert_eq!(std::fs::read_to_string(&bad).unwrap(), "abcd");

    let nonhex = dir.0.join("nonhex.key");
    let content = "z".repeat(64);
    std::fs::write(&nonhex, &content).unwrap();
    assert!(matches!(MasterKey::load_or_create(&nonhex), Err(Error::Corrupt(_))));
    assert_eq!(std::fs::read_to_string(&nonhex).unwrap(), content);
}

fn rec(ts_ms: i64, key_id: &str, key_name: &str) -> RequestRecord {
    RequestRecord {
        id: 0,
        ts_ms,
        key_id: key_id.into(),
        key_name: key_name.into(),
        owner: None,
        account_id: None,
        account_name: None,
        pool: None,
        model: None,
        session_id: None,
        path: "/v1/messages".into(),
        status: 200,
        duration_ms: 10,
        attempts: 1,
        usage: Usage::default(),
        error: None,
        switched: false,
        provider: Provider::Anthropic,
        paid: false,
        cost_micros: None,
        cost_source: None,
    }
}

fn tokens(input: u64, output: u64, cc: u64, cr: u64) -> Usage {
    Usage { input_tokens: input, output_tokens: output, cache_creation_input_tokens: cc, cache_read_input_tokens: cr }
}

#[test]
fn ledger_insert_and_recent_order() {
    let s = store();
    let mut r = rec(300, "k1", "one");
    r.owner = Some("alice".into());
    r.account_id = Some("a1".into());
    r.account_name = Some("acc".into());
    r.pool = Some("default".into());
    r.model = Some("claude-x".into());
    r.session_id = Some("sess".into());
    r.status = 529;
    r.attempts = 3;
    r.usage = tokens(1, 2, 3, 4);
    r.error = Some("all accounts busy".into());
    let id_a = s.record_request(&r).unwrap();
    let id_b = s.record_request(&rec(100, "k1", "one")).unwrap();
    let id_c = s.record_request(&rec(300, "k2", "two")).unwrap();
    let id_d = s.record_request(&rec(200, "k2", "two")).unwrap();
    assert!(id_a > 0);

    let recent = s.recent_requests(10).unwrap();
    assert_eq!(recent.iter().map(|r| r.id).collect::<Vec<_>>(), vec![id_c, id_a, id_d, id_b]);
    let mut expected = r.clone();
    expected.id = id_a;
    assert_eq!(recent[1], expected);
    assert_eq!(s.recent_requests(2).unwrap().len(), 2);
}

/// Six requests over three keys, two owners, two accounts plus none, two models, two pools.
type SeedRow<'a> = (i64, &'a str, &'a str, Option<&'a str>, Option<(&'a str, &'a str)>, &'a str, &'a str, u16, Usage);

fn seed_ledger(s: &Store) {
    let rows: [SeedRow; 6] = [
        (1000, "k1", "old-name", Some("alice"), Some(("a1", "acc-one")), "opus", "default", 200, tokens(10, 5, 0, 0)),
        (
            2000,
            "k1",
            "new-name",
            Some("alice"),
            Some(("a1", "acc-one-renamed")),
            "opus",
            "default",
            429,
            tokens(0, 0, 0, 0),
        ),
        (
            3000,
            "k2",
            "bob-laptop",
            Some("bob"),
            Some(("a2", "acc-two")),
            "sonnet",
            "team",
            200,
            tokens(100, 50, 20, 30),
        ),
        (4000, "k2", "bob-laptop", Some("bob"), None, "sonnet", "team", 503, tokens(0, 0, 0, 0)),
        (5000, "k3", "shared", None, Some(("a1", "acc-one-renamed")), "opus", "default", 200, tokens(1, 1, 1, 1)),
        (500, "k1", "ancient", Some("alice"), Some(("a1", "acc-one")), "opus", "default", 200, tokens(1000, 0, 0, 0)),
    ];
    for (ts, key_id, key_name, owner, account, model, pool, status, usage) in rows {
        let mut r = rec(ts, key_id, key_name);
        r.owner = owner.map(Into::into);
        r.account_id = account.map(|a| a.0.into());
        r.account_name = account.map(|a| a.1.into());
        r.model = Some(model.into());
        r.pool = Some(pool.into());
        r.status = status;
        r.usage = usage;
        s.record_request(&r).unwrap();
    }
}

fn row(group: &str, label: &str, requests: u64, errors: u64, t: Usage, last: i64) -> UsageRow {
    UsageRow {
        group: group.into(),
        label: label.into(),
        requests,
        errors,
        input_tokens: t.input_tokens,
        output_tokens: t.output_tokens,
        cache_creation_input_tokens: t.cache_creation_input_tokens,
        cache_read_input_tokens: t.cache_read_input_tokens,
        last_ts_ms: Some(last),
        cache_hit_rate: pg_core::cache_hit_rate(
            t.cache_read_input_tokens,
            t.cache_creation_input_tokens,
            t.input_tokens,
        ),
        switched: 0,
        cost_micros: 0,
        cost_usd: 0.0,
        paid_requests: 0,
        unknown_cost_requests: 0,
    }
}

#[test]
fn totals_window() {
    let s = store();
    seed_ledger(&s);
    let t = s.totals(1000).unwrap();
    assert_eq!(t.requests, 5);
    assert_eq!(t.errors, 2);
    assert_eq!(t.input_tokens, 111);
    assert_eq!(t.output_tokens, 56);
    assert_eq!(t.cache_creation_input_tokens, 21);
    assert_eq!(t.cache_read_input_tokens, 31);
    assert_eq!(t.active_keys, 3);
    assert_eq!(s.totals(10_000).unwrap(), Default::default());
}

#[test]
fn summary_by_key() {
    let s = store();
    seed_ledger(&s);
    assert_eq!(
        s.usage_summary(1000, GroupBy::Key).unwrap(),
        vec![
            row("k2", "bob-laptop", 2, 1, tokens(100, 50, 20, 30), 4000),
            row("k1", "new-name", 2, 1, tokens(10, 5, 0, 0), 2000),
            row("k3", "shared", 1, 0, tokens(1, 1, 1, 1), 5000),
        ]
    );
}

#[test]
fn summary_by_owner() {
    let s = store();
    seed_ledger(&s);
    assert_eq!(
        s.usage_summary(1000, GroupBy::Owner).unwrap(),
        vec![
            row("bob", "bob", 2, 1, tokens(100, 50, 20, 30), 4000),
            row("alice", "alice", 2, 1, tokens(10, 5, 0, 0), 2000),
            row("", "", 1, 0, tokens(1, 1, 1, 1), 5000),
        ]
    );
}

#[test]
fn summary_by_account() {
    let s = store();
    seed_ledger(&s);
    assert_eq!(
        s.usage_summary(1000, GroupBy::Account).unwrap(),
        vec![
            row("a2", "acc-two", 1, 0, tokens(100, 50, 20, 30), 3000),
            row("a1", "acc-one-renamed", 3, 1, tokens(11, 6, 1, 1), 5000),
            row("", "", 1, 1, tokens(0, 0, 0, 0), 4000),
        ]
    );
}

#[test]
fn summary_by_model_and_pool() {
    let s = store();
    seed_ledger(&s);
    assert_eq!(
        s.usage_summary(1000, GroupBy::Model).unwrap(),
        vec![
            row("sonnet", "sonnet", 2, 1, tokens(100, 50, 20, 30), 4000),
            row("opus", "opus", 3, 1, tokens(11, 6, 1, 1), 5000),
        ]
    );
    assert_eq!(
        s.usage_summary(1000, GroupBy::Pool).unwrap(),
        vec![
            row("team", "team", 2, 1, tokens(100, 50, 20, 30), 4000),
            row("default", "default", 3, 1, tokens(11, 6, 1, 1), 5000),
        ]
    );
}

#[test]
fn summary_ties_sort_by_requests() {
    let s = store();
    s.record_request(&rec(10, "few", "few")).unwrap();
    s.record_request(&rec(10, "many", "many")).unwrap();
    s.record_request(&rec(11, "many", "many")).unwrap();
    let rows = s.usage_summary(0, GroupBy::Key).unwrap();
    assert_eq!(rows.iter().map(|r| r.group.as_str()).collect::<Vec<_>>(), vec!["many", "few"]);
}

#[test]
fn series_zero_fill_and_edges() {
    let s = store();
    let start = 1_000_000;
    let bms = 60_000;
    let end = start + 3 * bms;
    let at = |ts: i64, key: &str, t: u64| {
        let mut r = rec(ts, key, key);
        r.usage = tokens(t, 0, 0, 0);
        s.record_request(&r).unwrap();
    };
    at(start - 1, "k1", 1000);
    at(start, "k1", 1);
    at(start + bms - 1, "k1", 2);
    at(start + bms, "k1", 4);
    at(end - 1, "k1", 8);
    at(end, "k1", 1000);
    at(start + 2 * bms + 5, "k2", 100);

    let tokens_series = s.usage_series(start, 60, 3, GroupBy::Key, Metric::Tokens).unwrap();
    assert_eq!(tokens_series.metric, Metric::Tokens);
    assert_eq!(tokens_series.start_ms, start);
    assert_eq!(tokens_series.bucket_secs, 60);
    let groups: Vec<(&str, &[u64])> =
        tokens_series.groups.iter().map(|g| (g.group.as_str(), g.points.as_slice())).collect();
    assert_eq!(groups, vec![("k2", &[0, 0, 100][..]), ("k1", &[3, 4, 8][..])]);

    let req_series = s.usage_series(start, 60, 3, GroupBy::Key, Metric::Requests).unwrap();
    let groups: Vec<(&str, &[u64])> =
        req_series.groups.iter().map(|g| (g.group.as_str(), g.points.as_slice())).collect();
    assert_eq!(groups, vec![("k1", &[2, 1, 1][..]), ("k2", &[0, 0, 1][..])]);

    let wide = s.usage_series(start, 60, 5, GroupBy::Owner, Metric::Requests).unwrap();
    assert_eq!(wide.groups.len(), 1);
    assert_eq!(wide.groups[0].group, "");
    assert_eq!(wide.groups[0].points, vec![2, 1, 2, 1, 0]);

    assert!(s.usage_series(start, 60, 0, GroupBy::Key, Metric::Tokens).unwrap().groups.is_empty());
    assert!(s.usage_series(start, 0, 3, GroupBy::Key, Metric::Tokens).unwrap().groups.is_empty());
    assert!(s.usage_series(end + bms, 60, 3, GroupBy::Key, Metric::Tokens).unwrap().groups.is_empty());
}

#[test]
fn prune() {
    let s = store();
    for ts in [10, 20, 30, 40] {
        s.record_request(&rec(ts, "k", "k")).unwrap();
    }
    assert_eq!(s.prune_requests(30).unwrap(), 2);
    assert_eq!(s.recent_requests(10).unwrap().iter().map(|r| r.ts_ms).collect::<Vec<_>>(), vec![40, 30]);
    assert_eq!(s.prune_requests(30).unwrap(), 0);
}

#[test]
fn ledger_survives_key_and_account_deletion() {
    let s = store();
    s.insert_account(&account("a1", "uuid-1"), &creds("a1")).unwrap();
    s.insert_key(&device_key("k1"), "h").unwrap();
    let mut r = rec(10, "k1", "laptop-k1");
    r.account_id = Some("a1".into());
    r.account_name = Some("name-a1".into());
    s.record_request(&r).unwrap();
    s.delete_key("k1").unwrap();
    s.delete_account("a1").unwrap();
    let rows = s.recent_requests(1).unwrap();
    assert_eq!(rows[0].key_name, "laptop-k1");
    assert_eq!(rows[0].account_name.as_deref(), Some("name-a1"));
}

#[test]
fn reopen_keeps_data() {
    let dir = TempDir::new();
    let path = dir.0.join("db.sqlite");
    {
        let s = Store::open(&path, key(3)).unwrap();
        s.insert_account(&account("a1", "uuid-1"), &creds("a1")).unwrap();
        s.insert_key(&device_key("k1"), "h").unwrap();
        s.set_setting("n", "v").unwrap();
        s.record_request(&rec(10, "k1", "x")).unwrap();
        let mode: String = s.lock().query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
    }
    let s = Store::open(&path, key(3)).unwrap();
    assert_eq!(s.get_account("a1").unwrap(), account("a1", "uuid-1"));
    assert_eq!(s.load_credentials("a1").unwrap(), creds("a1"));
    assert_eq!(s.get_key("k1").unwrap(), device_key("k1"));
    assert_eq!(s.get_setting("n").unwrap().as_deref(), Some("v"));
    assert_eq!(s.recent_requests(10).unwrap().len(), 1);
    let version: i64 = s.lock().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(version, crate::schema::MIGRATIONS.len() as i64);
    drop(s);
}

#[test]
fn poisoned_lock_is_recovered() {
    let s = store();
    let clone = s.clone();
    let _ = std::thread::spawn(move || {
        let _guard = clone.lock();
        panic!("poison the lock");
    })
    .join();
    assert!(s.conn.is_poisoned());
    s.set_setting("a", "b").unwrap();
    assert_eq!(s.get_setting("a").unwrap().as_deref(), Some("b"));
}

#[test]
fn migrates_a_version_1_database_in_place() {
    let dir = TempDir::new();
    let path = dir.0.join("poolgate.db");
    let alpha_creds = creds("a1");
    let bravo_creds = creds("a2");
    let old_quota = serde_json::json!({
        "five_hour": {"utilization": 0.25, "resets_at": 1_700_000_000, "status": "allowed"},
        "seven_day": {"utilization": 0.5, "resets_at": 1_700_500_000, "status": "allowed"},
        "extra": {"overage": {"utilization": null, "resets_at": null, "status": "rejected"}},
        "blocked_until": null,
        "model_blocked_until": {},
        "updated_at": 1_699_999_000
    })
    .to_string();
    let (alpha_blob, bravo_blob) = {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0)).unwrap();
        conn.execute_batch(crate::schema::V1).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        let insert = "INSERT INTO accounts (id, name, email, account_uuid, org_uuid, org_name, tier, pools, priority, \
                      enabled, status, quota, token_expires_at, created_at, last_used_at) \
                      VALUES (?1, ?2, ?3, ?4, 'org-1', NULL, 'default_claude_max_20x', ?5, ?6, ?7, ?8, ?9, 5000, ?10, ?11)";
        conn.execute(
            insert,
            rusqlite::params![
                "a1",
                "alpha",
                "a@x.test",
                "uuid-1",
                "[\"default\"]",
                0,
                1,
                "ready",
                old_quota,
                1000,
                1200
            ],
        )
        .unwrap();
        conn.execute(
            insert,
            rusqlite::params!["a2", "bravo", "b@x.test", "uuid-2", "[\"team\",\"default\"]", 1, 0, "needs_login", "{\"five_hour\":{\"utilization\":null,\"resets_at\":null,\"status\":null},\"seven_day\":{\"utilization\":null,\"resets_at\":null,\"status\":null},\"blocked_until\":null,\"updated_at\":null}", 2000, Option::<i64>::None],
        )
        .unwrap();
        let alpha_blob = crate::seal::seal(&key(5), "a1", &alpha_creds).unwrap();
        let bravo_blob = crate::seal::seal(&key(5), "a2", &bravo_creds).unwrap();
        conn.execute("INSERT INTO credentials (account_id, sealed) VALUES ('a1', ?1)", [&alpha_blob]).unwrap();
        conn.execute("INSERT INTO credentials (account_id, sealed) VALUES ('a2', ?1)", [&bravo_blob]).unwrap();
        conn.execute(
            "INSERT INTO keys (id, name, owner, route, secret_hash, enabled, created_at, last_used_at) \
             VALUES ('k1', 'laptop', 'alice', '[\"team\",\"default\"]', 'hash-k1', 1, 100, 150)",
            [],
        )
        .unwrap();
        for (n, v) in
            [("admin_token_hash", "admin-hash"), ("public_url", "http://gate:8080"), ("distribute_sessions", "even")]
        {
            conn.execute("INSERT INTO settings (name, value) VALUES (?1, ?2)", [n, v]).unwrap();
        }
        conn.execute(
            "INSERT INTO requests (ts_ms, key_id, key_name, owner, account_id, account_name, pool, model, session_id, \
             path, status, duration_ms, attempts, input_tokens, output_tokens, cache_creation_input_tokens, \
             cache_read_input_tokens, error) VALUES (10, 'k1', 'laptop', 'alice', 'a1', 'alpha', 'default', \
             'claude-opus-5-5', 's1', '/v1/messages', 200, 42, 1, 2, 4, 7812, 0, NULL)",
            [],
        )
        .unwrap();
        (alpha_blob, bravo_blob)
    };

    let check = |s: &Store| {
        let version: i64 = s.lock().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, crate::schema::MIGRATIONS.len() as i64);

        let a = s.get_account("a1").unwrap();
        assert_eq!(
            (a.name.as_str(), a.email.as_deref(), a.account_uuid.as_str()),
            ("alpha", Some("a@x.test"), "uuid-1")
        );
        assert_eq!(
            (a.pools.clone(), a.priority, a.enabled, a.status),
            (vec!["default".to_string()], 0, true, AccountStatus::Ready)
        );
        assert_eq!((a.token_expires_at, a.created_at, a.last_used_at), (Some(5000), 1000, Some(1200)));
        assert_eq!(a.quota.five_hour.utilization, Some(0.25));
        assert_eq!(a.quota.seven_day.resets_at, Some(1_700_500_000));
        assert_eq!(a.quota.extra["overage"].status.as_deref(), Some("rejected"));
        assert_eq!(a.quota.updated_at, Some(1_699_999_000));
        assert_eq!((a.quota.unified_status.clone(), a.quota.session_window), (None, None));
        assert_eq!(a.refresh_expires_at, Some(1000 + pg_core::ASSUMED_REFRESH_LIFETIME_SECS));
        assert!(a.refresh_expiry_assumed);
        assert_eq!((a.refusal.clone(), a.last_probe.clone()), (None, None));

        let b = s.get_account("a2").unwrap();
        assert_eq!((b.status, b.enabled, b.priority), (AccountStatus::NeedsLogin, false, 1));
        assert_eq!(b.pools, vec!["team".to_string(), "default".to_string()]);
        assert_eq!(b.refresh_expires_at, Some(2000 + pg_core::ASSUMED_REFRESH_LIFETIME_SECS));

        assert_eq!(s.load_credentials("a1").unwrap(), alpha_creds);
        assert_eq!(s.load_credentials("a2").unwrap(), bravo_creds);
        assert_eq!(raw_blob(s, "a1"), alpha_blob);
        assert_eq!(raw_blob(s, "a2"), bravo_blob);

        let (k, hash) = s.get_key_with_hash("k1").unwrap().unwrap();
        assert_eq!((k.name.as_str(), k.owner.as_deref(), hash.as_str()), ("laptop", Some("alice"), "hash-k1"));
        assert_eq!(
            (k.route.clone(), k.created_at, k.last_used_at),
            (vec!["team".to_string(), "default".to_string()], 100, Some(150))
        );
        assert_eq!(s.get_setting("admin_token_hash").unwrap().as_deref(), Some("admin-hash"));
        assert_eq!(s.get_setting("public_url").unwrap().as_deref(), Some("http://gate:8080"));
        assert_eq!(s.get_setting("distribute_sessions").unwrap().as_deref(), Some("even"));

        let rows = s.recent_requests(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].usage, tokens(2, 4, 7812, 0));
        assert_eq!((rows[0].status, rows[0].duration_ms, rows[0].switched), (200, 42, false));
        assert_eq!(rows[0].session_id.as_deref(), Some("s1"));
    };

    let s = Store::open(&path, key(5)).unwrap();
    check(&s);
    // The database as it was is kept, still at version 1, readable by the build before.
    let backup = dir.0.join("poolgate.db.v1.bak");
    assert_eq!(s.migration_backup(), Some(backup.as_path()));
    {
        let old = rusqlite::Connection::open(&backup).unwrap();
        let version: i64 = old.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, 1);
        let names: Vec<String> = old
            .prepare("SELECT name FROM accounts ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(names, ["alpha", "bravo"]);
        let blob: Vec<u8> =
            old.query_row("SELECT sealed FROM credentials WHERE account_id = 'a1'", [], |r| r.get(0)).unwrap();
        assert_eq!(blob, alpha_blob);
    }
    // The upgraded store takes the new fields.
    s.set_refusal("a1", Some(&pg_core::AccountRefusal { code: "http_403".into(), message: "no".into(), at: 9 }))
        .unwrap();
    s.set_refusal("a1", None).unwrap();
    drop(s);

    let s = Store::open(&path, key(5)).unwrap();
    check(&s);
    assert_eq!(s.migration_backup(), None, "a current schema is not copied");
    drop(s);
}

#[test]
fn a_taken_backup_name_gets_a_number_and_a_new_database_none() {
    let dir = TempDir::new();
    let fresh = Store::open(&dir.0.join("new.db"), key(1)).unwrap();
    assert_eq!(fresh.migration_backup(), None);
    drop(fresh);

    let path = dir.0.join("poolgate.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(crate::schema::V1).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
    }
    std::fs::write(dir.0.join("poolgate.db.v1.bak"), b"an older copy").unwrap();
    let s = Store::open(&path, key(1)).unwrap();
    assert_eq!(s.migration_backup(), Some(dir.0.join("poolgate.db.v1.1.bak").as_path()));
    assert_eq!(std::fs::read(dir.0.join("poolgate.db.v1.bak")).unwrap(), b"an older copy");
}

#[cfg(unix)]
#[test]
fn a_new_database_and_a_migration_copy_are_their_owners_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

    let dir = TempDir::new();
    let new = dir.0.join("new.db");
    let s = Store::open(&new, key(1)).unwrap();
    s.insert_key(&device_key("k1"), "hash-k1").unwrap();
    assert_eq!(mode(&new), 0o600);
    for beside in ["new.db-wal", "new.db-shm"] {
        let path = dir.0.join(beside);
        assert!(path.exists(), "{beside} is there while the store is open");
        assert_eq!(mode(&path), 0o600, "{beside}");
    }
    drop(s);

    // A database from an earlier build keeps the mode it has; the copy made of it does not.
    let path = dir.0.join("poolgate.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(crate::schema::V1).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let s = Store::open(&path, key(1)).unwrap();
    assert_eq!(mode(&path), 0o644);
    assert_eq!(mode(s.migration_backup().unwrap()), 0o600);
}

#[test]
fn a_refresh_keeps_a_sooner_held_refresh_expiry() {
    let s = store();
    s.insert_account(&account("a1", "uuid-1"), &creds("a1")).unwrap();
    s.set_refresh_expiry("a1", Some(5_000), true).unwrap();
    // A later stated date does not push the held one while it is ahead.
    assert_eq!(s.save_refreshed_credentials("a1", &creds("r1"), Some(9_000), 1_000).unwrap(), (Some(5_000), true));
    // A sooner one wins, and is no estimate.
    assert_eq!(s.save_refreshed_credentials("a1", &creds("r2"), Some(4_000), 1_000).unwrap(), (Some(4_000), false));
    let got = s.get_account("a1").unwrap();
    assert_eq!((got.refresh_expires_at, got.refresh_expiry_assumed), (Some(4_000), false));
    assert_eq!(s.load_credentials("a1").unwrap(), creds("r2"));
}

#[test]
fn session_seeds_are_the_latest_served_request_of_each_session_and_model() {
    use pg_core::pool::SessionSeed;
    let s = store();
    let served = |ts: i64, session: &str, model: &str, account: &str, status: u16| {
        let mut r = rec(ts, "k1", "one");
        r.session_id = Some(session.into());
        r.model = Some(model.into());
        r.account_id = Some(account.into());
        r.pool = Some("default".into());
        r.status = status;
        s.record_request(&r).unwrap();
    };
    served(1_000, "s", "opus", "a1", 200);
    served(2_000, "s", "opus", "a2", 200);
    served(3_000, "s", "opus", "a1", 529);
    served(2_500, "s", "fable", "a1", 200);
    served(500, "old", "opus", "a1", 200);
    let mut no_account = rec(4_000, "k1", "one");
    no_account.session_id = Some("t".into());
    no_account.status = 503;
    s.record_request(&no_account).unwrap();

    let seed = |sid: &str, model: &str, account: &str, at: i64| SessionSeed {
        session_id: sid.into(),
        model: Some(model.into()),
        account_id: account.into(),
        pool: Some("default".into()),
        at,
    };
    assert_eq!(s.session_seeds(900, 100).unwrap(), [seed("s", "fable", "a1", 2), seed("s", "opus", "a2", 2)]);
    assert_eq!(s.session_seeds(0, 1).unwrap().len(), 1);

    // A later request of the session served by a paid account seeds nothing.
    let mut paid_row = rec(5_000, "k1", "one");
    paid_row.session_id = Some("s".into());
    paid_row.model = Some("opus".into());
    paid_row.account_id = Some("p1".into());
    paid_row.pool = Some("default".into());
    paid_row.paid = true;
    s.record_request(&paid_row).unwrap();
    assert_eq!(s.session_seeds(900, 100).unwrap(), [seed("s", "fable", "a1", 2), seed("s", "opus", "a2", 2)]);
}

#[test]
fn a_schema_from_a_later_build_is_refused() {
    let dir = TempDir::new();
    let path = dir.0.join("db.sqlite");
    drop(Store::open(&path, key(1)).unwrap());
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
    }
    assert!(matches!(Store::open(&path, key(1)), Err(Error::Corrupt(_))));
}

#[test]
fn account_fields_with_their_own_writers() {
    use pg_core::{AccountRefusal, ProbeOutcome, ProbeRecord};
    let s = store();
    let mut a = account("a1", "uuid-1");
    a.refusal = Some(AccountRefusal { code: "account_on_hold".into(), message: "held".into(), at: 50 });
    a.last_probe = Some(ProbeRecord {
        at: 60,
        outcome: ProbeOutcome::Refused,
        http_status: Some(403),
        message: Some("refused".into()),
    });
    s.insert_account(&a, &creds("a1")).unwrap();
    assert_eq!(s.get_account("a1").unwrap(), a);

    // A stale snapshot written through update_account moves none of them.
    let mut stale = a.clone();
    stale.name = "renamed".into();
    stale.refusal = None;
    stale.last_probe = None;
    stale.refresh_expires_at = None;
    stale.refresh_expiry_assumed = false;
    s.update_account(&stale).unwrap();
    let got = s.get_account("a1").unwrap();
    assert_eq!(got.name, "renamed");
    assert_eq!((got.refusal, got.last_probe.clone()), (a.refusal.clone(), a.last_probe.clone()));
    assert_eq!((got.refresh_expires_at, got.refresh_expiry_assumed), (a.refresh_expires_at, true));

    s.set_refusal("a1", None).unwrap();
    assert_eq!(s.get_account("a1").unwrap().refusal, None);
    let ok = ProbeRecord { at: 70, outcome: ProbeOutcome::Ok, http_status: None, message: None };
    s.set_last_probe("a1", &ok).unwrap();
    assert_eq!(s.get_account("a1").unwrap().last_probe, Some(ok.clone()));

    s.set_refresh_expiry("a1", Some(777), true).unwrap();
    let mut refreshed = creds("a1-r");
    refreshed.expires_at = 9000;
    assert_eq!(s.save_refreshed_credentials("a1", &refreshed, None, 500).unwrap(), (Some(777), true));
    let got = s.get_account("a1").unwrap();
    assert_eq!(
        (got.token_expires_at, got.refresh_expires_at, got.refresh_expiry_assumed),
        (Some(9000), Some(777), true)
    );
    assert_eq!(s.load_credentials("a1").unwrap(), refreshed);
    assert_eq!(s.save_refreshed_credentials("a1", &refreshed, Some(888), 800).unwrap(), (Some(888), false));
    let got = s.get_account("a1").unwrap();
    assert_eq!((got.refresh_expires_at, got.refresh_expiry_assumed), (Some(888), false));

    // A sign-in writes the account, its credentials, its refresh expiry and its refusal at once;
    // the quota and the last probe stay.
    let quota = QuotaState { blocked_until: Some(5), ..Default::default() };
    s.save_quota("a1", &quota).unwrap();
    s.set_refusal("a1", a.refusal.as_ref()).unwrap();
    let mut signed = s.get_account("a1").unwrap();
    signed.status = AccountStatus::Ready;
    signed.tier = Some("default_claude_max_5x".into());
    signed.refusal = None;
    signed.refresh_expires_at = Some(999);
    signed.refresh_expiry_assumed = true;
    signed.quota = QuotaState::default();
    signed.last_probe = None;
    let mut fresh = creds("a1-signin");
    fresh.expires_at = 12_000;
    s.save_sign_in(&signed, &fresh).unwrap();
    let got = s.get_account("a1").unwrap();
    assert_eq!(got.tier.as_deref(), Some("default_claude_max_5x"));
    assert_eq!((got.refusal, got.refresh_expires_at, got.refresh_expiry_assumed), (None, Some(999), true));
    assert_eq!((got.token_expires_at, got.quota, got.last_probe), (Some(12_000), quota, Some(ok)));
    assert_eq!(s.load_credentials("a1").unwrap(), fresh);

    assert!(matches!(s.set_refusal("nope", None), Err(Error::NotFound)));
    assert!(matches!(s.set_refresh_expiry("nope", None, false), Err(Error::NotFound)));
    assert!(matches!(
        s.set_last_probe(
            "nope",
            &ProbeRecord { at: 1, outcome: ProbeOutcome::Failed, http_status: None, message: None }
        ),
        Err(Error::NotFound)
    ));
    assert!(matches!(s.save_refreshed_credentials("nope", &creds("x"), Some(1), 0), Err(Error::NotFound)));
    assert!(matches!(s.save_sign_in(&account("nope", "uuid-9"), &creds("x")), Err(Error::NotFound)));
    s.insert_account(&account("a2", "uuid-2"), &creds("a2")).unwrap();
    let mut clash = s.get_account("a2").unwrap();
    clash.account_uuid = "uuid-1".into();
    assert!(matches!(s.save_sign_in(&clash, &creds("x")), Err(Error::Conflict(_))));
    assert_eq!(s.load_credentials("a2").unwrap(), creds("a2"));
}

#[test]
fn ledger_cache_figures_and_switched() {
    let s = store();
    let mut miss = rec(1000, "k1", "one");
    miss.usage = tokens(2, 4, 7812, 0);
    miss.switched = true;
    let mut hit = rec(2000, "k1", "one");
    hit.usage = tokens(10, 5, 0, 90);
    let mut bare = rec(3000, "k2", "two");
    bare.usage = tokens(7, 1, 0, 0);
    for r in [&miss, &hit, &bare] {
        s.record_request(r).unwrap();
    }

    let recent = s.recent_requests(10).unwrap();
    assert_eq!(recent.iter().map(|r| r.switched).collect::<Vec<_>>(), vec![false, false, true]);

    let t = s.totals(0).unwrap();
    assert_eq!((t.requests, t.switched, t.cache_read_input_tokens, t.cache_creation_input_tokens), (3, 1, 90, 7812));
    assert_eq!(t.cache_hit_rate, Some(90.0 / (90.0 + 7812.0 + 19.0)));

    let rows = s.usage_summary(0, GroupBy::Key).unwrap();
    let k1 = rows.iter().find(|r| r.group == "k1").unwrap();
    assert_eq!((k1.switched, k1.cache_hit_rate), (1, Some(90.0 / (90.0 + 7812.0 + 12.0))));
    let k2 = rows.iter().find(|r| r.group == "k2").unwrap();
    assert_eq!((k2.switched, k2.cache_hit_rate), (0, Some(0.0)));
    assert_eq!(s.totals(2500).unwrap().cache_hit_rate, Some(0.0));
    assert_eq!(s.totals(9000).unwrap().cache_hit_rate, None);

    // Series totals cover exactly the series span: [1000, 3000) holds the first two rows.
    let series = s.usage_series(1000, 1, 2, GroupBy::Key, Metric::Requests).unwrap();
    assert_eq!((series.totals.requests, series.totals.switched, series.totals.active_keys), (2, 1, 1));
    assert_eq!(series.totals.cache_hit_rate, k1.cache_hit_rate);
    assert_eq!(s.usage_series(1000, 0, 2, GroupBy::Key, Metric::Requests).unwrap().totals, Default::default());
}

#[test]
fn prune_ledger_by_retention() {
    let s = store();
    let day = 86_400_000;
    let now = 1_000 * day;
    for ts in [now - 91 * day, now - 90 * day - 1, now - 90 * day, now - 89 * day, now] {
        s.record_request(&rec(ts, "k", "k")).unwrap();
    }
    assert_eq!(s.prune_ledger(now, 0).unwrap(), 0);
    assert_eq!(s.recent_requests(10).unwrap().len(), 5);
    assert_eq!(s.prune_ledger(now, 90).unwrap(), 2);
    assert_eq!(s.recent_requests(10).unwrap().len(), 3);
    assert_eq!(s.prune_ledger(now, 3650).unwrap(), 0);
}

fn openrouter(cap: i64) -> ApiKeyConfig {
    ApiKeyConfig {
        vendor: ApiVendor::Openrouter,
        upstream_base: "https://openrouter.ai/api".into(),
        auth_scheme: AuthScheme::Bearer,
        models: vec!["claude-*".into()],
        direct_models: vec!["*/*".into()],
        model_map: [("claude-sonnet-5".to_string(), "anthropic/claude-sonnet-5".to_string())].into(),
        strip_request_fields: vec!["metadata".into()],
        prices: vec![PriceRule {
            pattern: "*".into(),
            input: 3_000_000,
            output: 15_000_000,
            cache_read: 300_000,
            cache_write: 3_750_000,
        }],
        daily_cap_micros: cap,
    }
}

fn api_account(id: &str) -> Account {
    let mut a = account(id, id);
    a.kind = AccountKind::ApiKey;
    a.api = Some(openrouter(5_000_000));
    a.refresh_expires_at = None;
    a.refresh_expiry_assumed = false;
    a.token_expires_at = Some(i64::MAX);
    a
}

#[test]
fn migrates_a_version_2_database_in_place() {
    let dir = TempDir::new();
    let path = dir.0.join("poolgate.db");
    let alpha_creds = creds("a1");
    let quota = serde_json::json!({
        "five_hour": {"utilization": null, "resets_at": null, "status": null},
        "seven_day": {"utilization": 0.16, "resets_at": 1_796_742_000, "status": "allowed"},
        "extra": {"7d_oi": {"utilization": 0.3, "resets_at": 1_796_742_000, "status": null}},
        "blocked_until": null, "model_blocked_until": {}, "updated_at": 1_796_000_000,
        "unified_status": "allowed", "unified_status_at": 1_796_000_000, "session_window": false
    })
    .to_string();
    let refusal = r#"{"code":"http_403","message":"no","at":7}"#;
    let probe = r#"{"at":8,"outcome":"ok"}"#;
    let alpha_blob = {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0)).unwrap();
        for step in &crate::schema::MIGRATIONS[..2] {
            conn.execute_batch(step).unwrap();
        }
        conn.pragma_update(None, "user_version", 2).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, name, email, account_uuid, org_uuid, org_name, tier, pools, priority, enabled, \
             status, quota, token_expires_at, created_at, last_used_at, refresh_expires_at, refresh_expiry_assumed, \
             refusal, last_probe) VALUES ('a1', 'alpha', 'a@x.test', 'uuid-1', 'org-1', 'Org', 'default_claude_max_20x', \
             '[\"default\"]', 0, 1, 'ready', ?1, 5000, 1000, 1200, 3000, 0, ?2, ?3)",
            rusqlite::params![quota, refusal, probe],
        )
        .unwrap();
        let blob = crate::seal::seal(&key(5), "a1", &alpha_creds).unwrap();
        conn.execute("INSERT INTO credentials (account_id, sealed) VALUES ('a1', ?1)", [&blob]).unwrap();
        conn.execute(
            "INSERT INTO keys (id, name, owner, route, secret_hash, enabled, created_at, last_used_at) \
             VALUES ('k1', 'laptop', 'alice', '[\"default\"]', 'hash-k1', 1, 100, 150)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO requests (ts_ms, key_id, key_name, owner, account_id, account_name, pool, model, session_id, \
             path, status, duration_ms, attempts, input_tokens, output_tokens, cache_creation_input_tokens, \
             cache_read_input_tokens, error, switched) VALUES (10, 'k1', 'laptop', 'alice', 'a1', 'alpha', 'default', \
             'claude-opus-5-5', 's1', '/v1/messages', 200, 42, 1, 2, 4, 7812, 0, NULL, 1)",
            [],
        )
        .unwrap();
        blob
    };

    let check = |s: &Store| {
        let version: i64 = s.lock().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, crate::schema::MIGRATIONS.len() as i64);
        let a = s.get_account("a1").unwrap();
        assert_eq!((a.provider, a.kind, a.api.clone(), a.spend), (Provider::Anthropic, AccountKind::Oauth, None, None));
        assert_eq!((a.name.as_str(), a.account_uuid.as_str(), a.org_name.as_deref()), ("alpha", "uuid-1", Some("Org")));
        assert_eq!((a.refresh_expires_at, a.refresh_expiry_assumed), (Some(3000), false));
        assert_eq!(a.quota.seven_day.utilization, Some(0.16));
        assert_eq!(a.quota.extra["7d_oi"].utilization, Some(0.3));
        assert_eq!(a.quota.session_window, Some(false));
        assert!(a.quota.model_denied.is_empty());
        assert_eq!(a.refusal.as_ref().map(|r| r.code.as_str()), Some("http_403"));
        assert_eq!(a.last_probe.as_ref().map(|p| p.at), Some(8));
        assert_eq!(raw_blob(s, "a1"), alpha_blob);
        assert_eq!(s.load_credentials("a1").unwrap(), alpha_creds);

        let (k, hash) = s.get_key_with_hash("k1").unwrap().unwrap();
        assert_eq!((hash.as_str(), k.allow_paid, k.paid_daily_cap_micros), ("hash-k1", false, None));
        assert_eq!((k.name.as_str(), k.last_used_at), ("laptop", Some(150)));

        let rows = s.recent_requests(10).unwrap();
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!((r.provider, r.paid, r.cost_micros, r.cost_source), (Provider::Anthropic, false, None, None));
        assert_eq!((r.usage, r.switched), (tokens(2, 4, 7812, 0), true));
        let raw: (String, String, i64, i64, String, i64) = s
            .lock()
            .query_row(
                "SELECT a.provider, a.kind, k.allow_paid, r.paid, r.provider, (r.cost_micros IS NULL) \
                 FROM accounts a, keys k, requests r",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(raw, ("anthropic".into(), "oauth".into(), 0, 0, "anthropic".into(), 1));
        let t = s.totals(0).unwrap();
        assert_eq!((t.requests, t.cost_micros, t.paid_requests, t.unknown_cost_requests), (1, 0, 0, 0));
    };

    let s = Store::open(&path, key(5)).unwrap();
    check(&s);
    let backup = dir.0.join("poolgate.db.v2.bak");
    assert_eq!(s.migration_backup(), Some(backup.as_path()));
    {
        let old = rusqlite::Connection::open(&backup).unwrap();
        let version: i64 = old.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, 2);
        let blob: Vec<u8> =
            old.query_row("SELECT sealed FROM credentials WHERE account_id = 'a1'", [], |r| r.get(0)).unwrap();
        assert_eq!(blob, alpha_blob);
        let has_provider: i64 = old
            .query_row("SELECT COUNT(*) FROM pragma_table_info('accounts') WHERE name = 'provider'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(has_provider, 0, "the backup is the database as it was");
    }
    drop(s);
    for _ in 0..2 {
        let s = Store::open(&path, key(5)).unwrap();
        check(&s);
        assert_eq!(s.migration_backup(), None, "a current schema is not copied");
        drop(s);
    }
}

#[test]
fn the_next_schema_version_is_refused_and_left_as_it_is() {
    let dir = TempDir::new();
    let path = dir.0.join("db.sqlite");
    let later = crate::schema::MIGRATIONS.len() as i64 + 1;
    drop(Store::open(&path, key(1)).unwrap());
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", later).unwrap();
    }
    assert!(matches!(Store::open(&path, key(1)), Err(Error::Corrupt(_))));
    let conn = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(version, later, "a refused database is left as it is");
}

#[test]
fn migrates_a_version_3_database_in_place() {
    let dir = TempDir::new();
    let path = dir.0.join("poolgate.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0)).unwrap();
        for step in &crate::schema::MIGRATIONS[..3] {
            conn.execute_batch(step).unwrap();
        }
        conn.pragma_update(None, "user_version", 3).unwrap();
        conn.execute(
            "INSERT INTO keys (id, name, owner, route, secret_hash, enabled, created_at, last_used_at, allow_paid, \
             paid_daily_cap_micros) VALUES ('k1', 'laptop', NULL, '[\"default\"]', 'hash-k1', 1, 100, 150, 1, 2000000)",
            [],
        )
        .unwrap();
    }

    let s = Store::open(&path, key(5)).unwrap();
    let version: i64 = s.lock().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(version, crate::schema::MIGRATIONS.len() as i64);
    assert_eq!(s.migration_backup(), Some(dir.0.join("poolgate.db.v3.bak").as_path()));
    let (k, hash) = s.get_key_with_hash("k1").unwrap().unwrap();
    assert_eq!((hash.as_str(), k.allow_paid, k.paid_daily_cap_micros), ("hash-k1", true, Some(2_000_000)));
    assert!(k.allowed_sources.is_empty(), "an existing key has no limit of its own");
    assert_eq!((k.max_in_flight, k.requests_per_minute, k.tokens_per_day), (None, None, None));
    assert_eq!(k.last_used_at, Some(150));
    drop(s);
    let old = rusqlite::Connection::open(dir.0.join("poolgate.db.v3.bak")).unwrap();
    let has_limits: i64 = old
        .query_row("SELECT COUNT(*) FROM pragma_table_info('keys') WHERE name = 'tokens_per_day'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(has_limits, 0, "the backup is the database as it was");
}

#[test]
fn key_limits_are_stored_and_survive_a_new_secret() {
    let s = store();
    let mut k = device_key("k1");
    k.allowed_sources = vec!["192.168.1.0/24".into(), "2001:db8::/32".into()];
    k.max_in_flight = Some(8);
    k.requests_per_minute = Some(100_000);
    k.tokens_per_day = Some(1_000_000_000_000);
    s.insert_key(&k, "hash-1").unwrap();
    assert_eq!(s.get_key("k1").unwrap(), k);
    s.set_key_secret("k1", "hash-2").unwrap();
    let (got, hash) = s.get_key_with_hash("k1").unwrap().unwrap();
    assert_eq!((got, hash.as_str()), (k.clone(), "hash-2"), "a new secret keeps the limits");

    k.allowed_sources.clear();
    k.max_in_flight = None;
    k.tokens_per_day = None;
    s.update_key(&k).unwrap();
    assert_eq!(s.list_keys().unwrap(), vec![k.clone()]);
    let raw: Option<String> =
        s.lock().query_row("SELECT allowed_sources FROM keys WHERE id = 'k1'", [], |r| r.get(0)).unwrap();
    assert_eq!(raw, None, "no ranges are stored as NULL");
}

#[test]
fn the_tokens_of_a_key_are_summed_over_a_time_range() {
    let s = store();
    for (ts, key_id, usage) in [
        (1_000, "k1", tokens(1, 2, 3, 4)),
        (1_500, "k1", tokens(10, 0, 0, 0)),
        (2_000, "k1", tokens(100, 0, 0, 0)),
        (1_200, "k2", tokens(7, 7, 7, 7)),
    ] {
        let mut r = rec(ts, key_id, key_id);
        r.usage = usage;
        r.status = if ts == 1_500 { 429 } else { 200 };
        s.record_request(&r).unwrap();
    }
    assert_eq!(s.key_tokens_between("k1", 1_000, 2_000).unwrap(), 20, "errors count, the end is excluded");
    assert_eq!(s.key_tokens_between("k1", 0, i64::MAX).unwrap(), 120);
    assert_eq!(s.key_tokens_between("k2", 1_000, 2_000).unwrap(), 28);
    assert_eq!(s.key_tokens_between("k3", 0, i64::MAX).unwrap(), 0);
}

#[test]
fn api_key_accounts_and_their_writers() {
    let s = store();
    let mut a = api_account("p1");
    let key_creds = Credentials {
        access_token: "sk-or-v1-KEY".into(),
        refresh_token: String::new(),
        expires_at: i64::MAX,
        scopes: vec![],
    };
    let reading = SpendReading {
        day: 20_833,
        usage_daily_micros: 1_250_000,
        limit_remaining_micros: Some(3_000_000),
        at: 1_800_000_000,
    };
    a.spend = Some(reading);
    s.insert_account(&a, &key_creds).unwrap();
    assert_eq!(s.get_account("p1").unwrap(), a);
    assert_eq!(s.load_credentials("p1").unwrap(), key_creds);

    // update_account writes `api`, never `spend`, `provider` or `kind`.
    let mut stale = a.clone();
    stale.name = "renamed".into();
    stale.spend = None;
    stale.provider = Provider::Codex;
    stale.kind = AccountKind::Oauth;
    stale.api.as_mut().unwrap().daily_cap_micros = 9_000_000;
    s.update_account(&stale).unwrap();
    let got = s.get_account("p1").unwrap();
    assert_eq!((got.name.as_str(), got.api.as_ref().unwrap().daily_cap_micros), ("renamed", 9_000_000));
    assert_eq!((got.spend, got.provider, got.kind), (Some(reading), Provider::Anthropic, AccountKind::ApiKey));

    // set_spend_reading moves only the reading.
    let later = SpendReading { usage_daily_micros: 2_000_000, at: 1_800_000_100, ..reading };
    s.set_spend_reading("p1", &later).unwrap();
    let got = s.get_account("p1").unwrap();
    assert_eq!((got.spend, got.name.as_str()), (Some(later), "renamed"));
    assert!(matches!(s.set_spend_reading("nope", &later), Err(Error::NotFound)));

    // save_sign_in writes provider, kind and api, and leaves the reading.
    let mut codex = account("c1", "chatgpt-account-1");
    codex.provider = Provider::Codex;
    s.insert_account(&codex, &creds("c1")).unwrap();
    s.set_spend_reading("c1", &later).unwrap();
    let mut signed = s.get_account("c1").unwrap();
    signed.spend = None;
    signed.tier = Some("pro".into());
    s.save_sign_in(&signed, &creds("c1-again")).unwrap();
    let got = s.get_account("c1").unwrap();
    assert_eq!(
        (got.provider, got.kind, got.tier.as_deref(), got.spend),
        (Provider::Codex, AccountKind::Oauth, Some("pro"), Some(later))
    );
}

#[test]
fn key_paid_fields() {
    let s = store();
    let mut k = device_key("k1");
    k.allow_paid = true;
    k.paid_daily_cap_micros = Some(2_000_000);
    s.insert_key(&k, "hash").unwrap();
    assert_eq!(s.get_key("k1").unwrap(), k);
    assert_eq!(s.get_key_with_hash("k1").unwrap().unwrap().1, "hash");
    k.allow_paid = false;
    k.paid_daily_cap_micros = None;
    k.last_used_at = Some(999);
    s.update_key(&k).unwrap();
    let got = s.get_key("k1").unwrap();
    assert_eq!((got.allow_paid, got.paid_daily_cap_micros, got.last_used_at), (false, None, None));
    assert_eq!(s.list_keys().unwrap(), vec![got]);
}

fn paid(ts_ms: i64, key_id: &str, account: Option<&str>, cost: Option<i64>) -> RequestRecord {
    let mut r = rec(ts_ms, key_id, key_id);
    r.paid = true;
    r.account_id = account.map(Into::into);
    r.cost_micros = cost;
    r.cost_source = cost.map(|_| CostSource::Reported);
    r
}

#[test]
fn spent_today_honours_utc_day_edges() {
    let s = store();
    let day = 20_000i64;
    let start = day * 86_400_000;
    let end = start + 86_400_000;
    for r in [
        paid(start - 1, "k1", Some("p1"), Some(1_000)),
        paid(start, "k1", Some("p1"), Some(10)),
        paid(start + 5, "k2", Some("p1"), Some(20)),
        paid(start + 6, "k2", Some("p2"), None),
        paid(start + 7, "k2", None, Some(4)),
        paid(end - 1, "k1", Some("p2"), Some(300)),
        paid(end, "k1", Some("p1"), Some(5_000)),
    ] {
        s.record_request(&r).unwrap();
    }
    let mut unpaid = rec(start + 8, "k1", "k1");
    unpaid.account_id = Some("p1".into());
    unpaid.cost_micros = Some(77);
    s.record_request(&unpaid).unwrap();

    let (accounts, keys) = s.spent_today(day).unwrap();
    assert_eq!(accounts, [("p1".to_string(), 30), ("p2".to_string(), 300)].into());
    assert_eq!(keys, [("k1".to_string(), 310), ("k2".to_string(), 24)].into());
    let (accounts, keys) = s.spent_today(day + 1).unwrap();
    assert_eq!((accounts, keys), ([("p1".to_string(), 5_000)].into(), [("k1".to_string(), 5_000)].into()));
}

#[test]
fn money_sums_past_the_integer_range_do_not_fail() {
    let s = store();
    let day = 20_000i64;
    let start = day * 86_400_000;
    for ts in [start, start + 1] {
        s.record_request(&paid(ts, "k1", Some("p1"), Some(i64::MAX))).unwrap();
    }
    let (accounts, keys) = s.spent_today(day).unwrap();
    assert_eq!((accounts["p1"], keys["k1"]), (i64::MAX, i64::MAX));
    assert_eq!(s.totals(start).unwrap().cost_micros, i64::MAX);
    assert_eq!(s.usage_summary(start, GroupBy::Key).unwrap()[0].cost_micros, i64::MAX);
}

#[test]
fn request_costs_and_their_sums() {
    let s = store();
    let mut known = paid(1_000, "k1", Some("p1"), Some(1_500_000));
    known.provider = Provider::Anthropic;
    let unknown = paid(2_000, "k1", Some("p1"), None);
    let mut codex = rec(3_000, "k2", "k2");
    codex.provider = Provider::Codex;
    codex.path = "/backend-api/codex/responses".into();
    s.record_request(&known).unwrap();
    let unknown_id = s.record_request(&unknown).unwrap();
    s.record_request(&codex).unwrap();

    let t = s.totals(0).unwrap();
    assert_eq!(
        (t.requests, t.cost_micros, t.cost_usd, t.paid_requests, t.unknown_cost_requests),
        (3, 1_500_000, 1.5, 2, 1)
    );

    s.set_request_cost(unknown_id, 250_000, CostSource::Generation).unwrap();
    assert!(matches!(s.set_request_cost(999, 1, CostSource::Priced), Err(Error::NotFound)));
    let row = s.recent_requests(10).unwrap().into_iter().find(|r| r.id == unknown_id).unwrap();
    assert_eq!((row.cost_micros, row.cost_source), (Some(250_000), Some(CostSource::Generation)));
    let t = s.totals(0).unwrap();
    assert_eq!((t.cost_micros, t.unknown_cost_requests), (1_750_000, 0));

    let by_provider = s.usage_summary(0, GroupBy::Provider).unwrap();
    let groups: Vec<(&str, u64, i64, u64)> =
        by_provider.iter().map(|r| (r.group.as_str(), r.requests, r.cost_micros, r.paid_requests)).collect();
    assert_eq!(groups, vec![("anthropic", 2, 1_750_000, 2), ("codex", 1, 0, 0)]);
    assert_eq!(by_provider[0].label, "anthropic");
    assert_eq!(by_provider[0].cost_usd, 1.75);

    let series = s.usage_series(0, 10, 1, GroupBy::Provider, Metric::Requests).unwrap();
    assert_eq!((series.totals.cost_micros, series.totals.paid_requests), (1_750_000, 2));
    let groups: Vec<(&str, &[u64])> = series.groups.iter().map(|g| (g.group.as_str(), g.points.as_slice())).collect();
    assert_eq!(groups, vec![("anthropic", &[2][..]), ("codex", &[1][..])]);
}

#[test]
fn ledger_pages_backwards_without_losing_rows_that_share_a_millisecond() {
    let s = store();
    // Twelve rows over three milliseconds, inserted out of order.
    let mut ids = Vec::new();
    for ts in [20, 10, 30, 20, 10, 30, 20, 10, 30, 20, 10, 30] {
        ids.push((ts, s.record_request(&rec(ts, "k", "key")).unwrap()));
    }
    let mut expected = ids.clone();
    expected.sort_by(|a, b| b.cmp(a));

    let mut seen = Vec::new();
    let mut before = None;
    loop {
        let page = s.requests_before(before, 5).unwrap();
        if page.is_empty() {
            break;
        }
        seen.extend(page.iter().map(|r| (r.ts_ms, r.id)));
        before = page.last().map(crate::LedgerPosition::of);
    }
    assert_eq!(seen, expected, "every row once, most recent first");
    assert_eq!(s.recent_requests(3).unwrap(), s.requests_before(None, 3).unwrap());

    // A bare millisecond reaches the rows strictly older than it.
    let older = s.requests_before(Some(crate::LedgerPosition::start_of(30)), 100).unwrap();
    assert_eq!(older.len(), 8);
    assert!(older.iter().all(|r| r.ts_ms < 30));
}

#[test]
fn ledger_range_reads_in_chunks_oldest_first() {
    let s = store();
    for ts in [5, 10, 10, 10, 15, 20, 20, 25] {
        s.record_request(&rec(ts, "k", "key")).unwrap();
    }
    let mut got = Vec::new();
    let mut after = None;
    loop {
        let chunk = s.requests_in_range(10, 25, after, 2).unwrap();
        if chunk.is_empty() {
            break;
        }
        assert!(chunk.len() <= 2);
        after = chunk.last().map(crate::LedgerPosition::of);
        got.extend(chunk);
    }
    assert_eq!(got.iter().map(|r| r.ts_ms).collect::<Vec<_>>(), vec![10, 10, 10, 15, 20, 20], "from in, to out");
    let mut ids: Vec<i64> = got.iter().map(|r| r.id).collect();
    let sorted = {
        let mut pairs: Vec<(i64, i64)> = got.iter().map(|r| (r.ts_ms, r.id)).collect();
        pairs.sort();
        pairs.into_iter().map(|p| p.1).collect::<Vec<_>>()
    };
    assert_eq!(ids, sorted);
    ids.dedup();
    assert_eq!(ids.len(), 6, "no row twice");
    assert!(s.requests_in_range(30, 40, None, 10).unwrap().is_empty());
}

#[test]
fn a_master_key_that_did_not_seal_the_data_is_told_at_once() {
    let dir = TempDir::new();
    let path = dir.0.join("poolgate.db");
    let s = Store::open(&path, key(1)).unwrap();
    s.check_master_key().unwrap();
    assert!(s.get_setting(crate::SETTING_MASTER_KEY_CHECK).unwrap().is_some(), "a new database gets its check value");
    drop(s);
    // Even with no credential stored, the check value tells another key.
    let other = Store::open(&path, key(2)).unwrap();
    assert!(matches!(other.check_master_key(), Err(Error::WrongMasterKey)));
    assert!(matches!(crate::check_master_key_of(&path, &key(2)), Err(Error::WrongMasterKey)));
    drop(other);
    let s = Store::open(&path, key(1)).unwrap();
    s.check_master_key().unwrap();
    crate::check_master_key_of(&path, &key(1)).unwrap();
    s.insert_account(&account("a1", "uuid-1"), &creds("a1")).unwrap();

    // A database made before the check value: its credentials tell.
    s.lock().execute("DELETE FROM settings WHERE name = ?1", [crate::SETTING_MASTER_KEY_CHECK]).unwrap();
    drop(s);
    assert!(matches!(crate::check_master_key_of(&path, &key(2)), Err(Error::WrongMasterKey)));
    let other = Store::open(&path, key(2)).unwrap();
    assert!(matches!(other.check_master_key(), Err(Error::WrongMasterKey)));
    assert!(other.get_setting(crate::SETTING_MASTER_KEY_CHECK).unwrap().is_none(), "a wrong key records nothing");
    drop(other);
    crate::check_master_key_of(&path, &key(1)).unwrap();
    assert!(Store::open(&path, key(1)).unwrap().get_setting(crate::SETTING_MASTER_KEY_CHECK).unwrap().is_none());
    let s = Store::open(&path, key(1)).unwrap();
    s.check_master_key().unwrap();
    assert!(s.get_setting(crate::SETTING_MASTER_KEY_CHECK).unwrap().is_some(), "the right key is recorded");
    drop(s);
    assert!(matches!(Store::open(&path, key(2)).unwrap().check_master_key(), Err(Error::WrongMasterKey)));
}

#[test]
fn master_key_load_and_write_new_never_create_nor_replace() {
    let dir = TempDir::new();
    let missing = dir.0.join("missing.key");
    assert!(matches!(MasterKey::load(&missing), Err(Error::Io(_))));
    assert!(!missing.exists(), "load creates nothing");

    let original = MasterKey::load_or_create(&dir.0.join("master.key")).unwrap();
    let copy_path = dir.0.join("copy.key");
    MasterKey::load(&dir.0.join("master.key")).unwrap().write_new(&copy_path).unwrap();
    assert_eq!(MasterKey::load(&copy_path).unwrap().bytes(), original.bytes());
    assert_eq!(std::fs::read(&copy_path).unwrap(), std::fs::read(dir.0.join("master.key")).unwrap());
    assert!(matches!(original.write_new(&copy_path), Err(Error::Io(_))), "an existing file is kept");
}

#[test]
fn a_backup_is_a_consistent_copy_taken_while_the_store_writes() {
    let dir = TempDir::new();
    let path = dir.0.join("poolgate.db");
    let s = Store::open(&path, key(3)).unwrap();
    s.insert_account(&account("a1", "uuid-1"), &creds("a1")).unwrap();
    s.insert_key(&device_key("k1"), "h").unwrap();
    for ts in 0..50 {
        s.record_request(&rec(ts, "k1", "x")).unwrap();
    }
    let writer = {
        let s = s.clone();
        std::thread::spawn(move || {
            for ts in 50..250 {
                s.record_request(&rec(ts, "k1", "x")).unwrap();
            }
        })
    };
    let target = dir.0.join("copy.db");
    crate::backup_database(&path, &target).unwrap();
    writer.join().unwrap();

    let copy = Store::open(&target, key(3)).unwrap();
    assert_eq!(copy.migration_backup(), None, "the copy has the current schema");
    assert_eq!(copy.get_account("a1").unwrap(), account("a1", "uuid-1"));
    assert_eq!(copy.load_credentials("a1").unwrap(), creds("a1"));
    assert_eq!(copy.get_key("k1").unwrap(), device_key("k1"));
    let rows = copy.requests_in_range(0, i64::MAX, None, 1000).unwrap();
    assert!(rows.len() >= 50, "the rows written before the copy are in it");
    let ts: Vec<i64> = rows.iter().map(|r| r.ts_ms).collect();
    assert_eq!(ts, (0..rows.len() as i64).collect::<Vec<_>>(), "a prefix of the writes, no hole");
    drop(copy);

    assert!(crate::backup_database(&path, &target).is_err(), "an existing target is never replaced");
    let empty = dir.0.join("empty.db");
    drop(rusqlite::Connection::open(&empty).unwrap());
    assert!(matches!(crate::backup_database(&empty, &dir.0.join("x.db")), Err(Error::Corrupt(_))));
    assert!(crate::backup_database(&dir.0.join("absent.db"), &dir.0.join("y.db")).is_err());
    assert!(!dir.0.join("absent.db").exists(), "a missing database is not created");
    drop(s);
}

/// The ledger pages and export chunks walk the `ts_ms` index and never sort the ledger.
#[test]
fn ledger_page_queries_walk_the_time_index() {
    let s = store();
    for ts in 0..50 {
        s.record_request(&rec(ts, "k", "key")).unwrap();
    }
    s.lock().execute_batch("ANALYZE").unwrap();
    for sql in [crate::usage::REQUESTS_BEFORE_SQL, crate::usage::REQUESTS_IN_RANGE_SQL] {
        let conn = s.lock();
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let values = rusqlite::params_from_iter(1..=stmt.parameter_count() as i64);
        let plan: Vec<String> =
            stmt.query_map(values, |row| row.get::<_, String>(3)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        let text = plan.join(" | ");
        assert!(text.contains("USING INDEX requests_ts"), "{text}");
        assert!(!text.contains("TEMP B-TREE") && !text.contains("MULTI-INDEX OR"), "{text}");
    }
}
