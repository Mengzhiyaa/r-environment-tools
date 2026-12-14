// Session measurements use the real stdio server. Timings exclude fixture generation.
use super::{json, Client, Duration, Instant, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

fn configure(cache: &Path) -> Client {
    let mut client = Client::spawn();
    client.send(
        json!({"jsonrpc":"2.0","id":0,"method":"configure","params":{"cacheDirectory":cache}}),
    );
    let reply = client.receive_response(&json!(0));
    assert_eq!(reply.get("result"), Some(&Value::Null), "{reply}");
    client
}

fn resolve(client: &mut Client, exe: &Path) -> Value {
    client.send(json!({"jsonrpc":"2.0","id":1,"method":"resolve","params":{"executable":exe}}));
    let reply = client.receive_response(&json!(1));
    assert_eq!(reply["result"]["executable"], json!(exe), "{reply}");
    reply["result"].clone()
}

#[test]
fn reuses_disk_and_memory_cache_and_detects_launch_changes() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let cache = home.join("cache");
    let exe = home.join("bin/R");
    let count = home.join("calls");
    fs::create_dir(home.join("bin")).unwrap();
    let install = |version: &str| {
        let script = format!(
            r#"#!/bin/sh
home=$(dirname "$(dirname "$0")")
if [ "$1" = RHOME ]; then echo "$home"; exit 0; fi
echo probe >> "$home/calls"
printf 'ret-r-installation-info\n%s\n%s\nx86_64-pc-linux-gnu\n' '{version}' "$home"
"#
        );
        fs::write(&exe, script).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    };
    install("4.4.1");
    let calls = || fs::read_to_string(&count).unwrap().lines().count();
    let mut first = configure(&cache);
    let baseline = resolve(&mut first, &exe);
    assert_eq!(baseline["version"], "4.4.1");
    first.assert_exits_after_eof();
    assert_eq!(calls(), 1);
    assert!(fs::read_dir(&cache).unwrap().next().is_some());
    let mut second = configure(&cache);
    for _ in 0..2 {
        assert_eq!(resolve(&mut second, &exe), baseline);
        assert_eq!(calls(), 1);
    }
    // Force a different mtime even on coarse filesystems.
    install("4.5.0");
    fs::File::open(&exe)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    assert_eq!(resolve(&mut second, &exe)["version"], "4.5.0");
    assert_eq!(calls(), 2);
    second.assert_exits_after_eof();
}

fn fixture(root: &Path, name: &str) -> PathBuf {
    let prefix = root.join(name);
    fs::create_dir_all(prefix.join("bin")).unwrap();
    fs::create_dir_all(prefix.join("conda-meta")).unwrap();
    fs::write(prefix.join("conda-meta/pixi"), "").unwrap();
    fs::create_dir_all(prefix.join("lib/R/library/base")).unwrap();
    fs::write(
        prefix.join("lib/R/library/base/DESCRIPTION"),
        "Built: R 4.4.1; x86_64-pc-linux-gnu; fixture\n",
    )
    .unwrap();
    // Deliberately unlaunchable so a successful discovery proves metadata-only resolution.
    fs::write(prefix.join("bin/R"), "fixture").unwrap();
    prefix
}

fn refresh(
    client: &mut Client,
    root: &Path,
    expected: &[PathBuf],
    phase: &str,
    launch: Option<Instant>,
) {
    let start = Instant::now();
    client.send(
        json!({"jsonrpc":"2.0","id":"scan","method":"refresh","params":{"searchPaths":[root]}}),
    );
    let mut first = None;
    let mut inventory = Vec::new();
    let response = loop {
        let timeout = Duration::from_secs(60).saturating_sub(start.elapsed());
        let message = client.messages.recv_timeout(timeout).unwrap().unwrap();
        if message["method"] == "installation" {
            first.get_or_insert_with(Instant::now);
            inventory.push(message);
        } else if message["id"] == "scan" {
            break message;
        }
    };
    let elapsed = start.elapsed();
    let first = first.expect("missing first installation");
    let server_ms = response["result"]["duration"].as_u64().unwrap();
    inventory.sort_by_key(|m| {
        PathBuf::from(
            m["params"]["locatorMetadata"]["environmentPath"]
                .as_str()
                .unwrap(),
        )
    });
    assert_eq!(inventory.len(), expected.len());
    for (notification, prefix) in inventory.iter().zip(expected) {
        let item = &notification["params"];
        assert_eq!(item["locatorMetadata"]["environmentPath"], json!(prefix));
        assert_eq!(item["executable"], json!(prefix.join("bin/R")));
        assert_eq!(item["home"], json!(prefix.join("lib/R")));
        assert_eq!(item["version"], "4.4.1");
        assert_eq!(item["kind"], "Pixi");
        assert_eq!(item["arch"], "x86_64");
        assert!(item["startupCommand"].is_null());
    }
    let rss_kib = fs::read_to_string(format!("/proc/{}/status", client.process.id()))
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))?
                .split_whitespace()
                .nth(1)?
                .parse::<u64>()
                .ok()
        });
    println!(
        "RET_SESSION {}",
        json!({"phase":phase,"count":expected.len(),"first_us":(first-start).as_micros(),
        "startup_to_first_us":launch.map(|instant|(first-instant).as_micros()),"rpc_us":elapsed.as_micros(),"server_ms":server_ms,"rss_kib":rss_kib})
    );
}

#[test]
fn inventory_across_sessions_and_churn() {
    for size in std::env::var("RET_BENCH_SIZES")
        .unwrap_or_else(|_| "10".into())
        .split(',')
    {
        let size: usize = size.parse().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().canonicalize().unwrap();
        let root = project.join(".pixi/envs");
        let cache = project.join("cache");
        fs::write(project.join("pixi.toml"), "").unwrap();
        let mut expected = (0..size)
            .map(|i| fixture(&root, &format!("env-{i:04}")))
            .collect::<Vec<_>>();
        let launch = Instant::now();
        let mut client = configure(&cache);
        refresh(&mut client, &root, &expected, "cold", Some(launch));
        client.assert_exits_after_eof();
        let launch = Instant::now();
        let mut client = configure(&cache);
        refresh(&mut client, &root, &expected, "restart", Some(launch));
        refresh(&mut client, &root, &expected, "warm", None);
        fs::remove_dir_all(expected.pop().unwrap()).unwrap();
        expected.push(fixture(&root, "replacement"));
        refresh(&mut client, &root, &expected, "replace", None);
        client.assert_exits_after_eof();
    }
}

#[test]
fn overlapping_resolves_keep_their_own_identity_and_allow_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let mut client = configure(&root.join("cache"));
    let started = Instant::now();
    for id in 1..=2 {
        let home = root.join(id.to_string());
        let exe = home.join("bin/R");
        fs::create_dir_all(home.join("bin")).unwrap();
        fs::write(
            &exe,
            r#"#!/bin/sh
home=$(dirname "$(dirname "$0")")
if [ "$1" = RHOME ]; then echo "$home"; exit 0; fi
touch "$home/started"
while [ ! -f "$home/../release" ]; do sleep 0.02; done
printf 'ret-r-installation-info\n4.4.1\n%s\nx86_64-pc-linux-gnu\n' "$home"
"#,
        )
        .unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        client
            .send(json!({"jsonrpc":"2.0","id":id,"method":"resolve","params":{"executable":exe}}));
    }
    while !root.join("1/started").is_file() || !root.join("2/started").is_file() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "probes did not overlap"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    client.send(json!({"jsonrpc":"2.0","id":3,"method":"configure","params":{}}));
    assert_eq!(
        client.receive_response(&json!(3)).get("result"),
        Some(&Value::Null)
    );
    fs::write(root.join("release"), "").unwrap();
    let mut expected = std::collections::BTreeSet::from([1, 2]);
    while !expected.is_empty() {
        let msg = client
            .messages
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        if msg.get("method").is_some() {
            continue;
        }
        let id = msg["id"].as_u64().unwrap();
        assert!(expected.remove(&id));
        assert_eq!(
            msg["result"]["executable"],
            json!(root.join(id.to_string()).join("bin/R"))
        );
    }
    client.assert_exits_after_eof();
}
