//! Round-trip latency benchmark for every Atrium MCP verb.
//!
//! `cargo bench -p atrium-cli --bench verbs` measures. `cargo test --all-targets` also runs this
//! binary, but without the `--bench` flag. That path is a smoke run on a tiny fixture with one
//! sample per case, so the harness stays correct without slowing the test suite.
//! See `docs/perf.md` for the options and the A/B workflow.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Fields that change between identical calls. Everything else must match across builds.
const VOLATILE_KEYS: &[&str] = &[
  "timingMs",
  "durationMs",
  "queueWaitMs",
  "snapshot",
  "cache",
  "file",
  "metrics",
];

/// The server runs at most four children at once, so four operations share one handoff wait.
const OPERATIONS_PER_SERVER: usize = 4;
const OPERATION_SERVERS: usize = 2;

struct Client {
  child: Child,
  stdin: Option<ChildStdin>,
  stdout: BufReader<ChildStdout>,
  next_id: u64,
}

impl Client {
  fn start(exe: &Path) -> Self {
    let mut child = Command::new(exe)
      .arg("mcp-server")
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::null())
      .spawn()
      .unwrap_or_else(|e| panic!("start {}: {e}", exe.display()));
    let stdin = child.stdin.take();
    let stdout = BufReader::new(child.stdout.take().expect("stdout"));
    let mut client = Self {
      child,
      stdin,
      stdout,
      next_id: 0,
    };
    let id = client.send(
      "initialize",
      json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "verbs-bench", "version": "1" }
      }),
    );
    client.receive(id);
    client
  }

  fn send(&mut self, method: &str, params: Value) -> u64 {
    self.next_id += 1;
    let frame = json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params });
    let stdin = self.stdin.as_mut().expect("stdin open");
    stdin
      .write_all(format!("{frame}\n").as_bytes())
      .and_then(|()| stdin.flush())
      .expect("write frame");
    self.next_id
  }

  fn send_call(&mut self, verb: &str, args: &Value) -> u64 {
    self.send("tools/call", json!({ "name": verb, "arguments": args }))
  }

  fn receive_line(&mut self) -> String {
    let mut line = String::new();
    let read = self.stdout.read_line(&mut line).expect("read frame");
    assert!(read > 0, "server closed stdout");
    line
  }

  fn receive(&mut self, id: u64) -> Value {
    loop {
      let message: Value = serde_json::from_str(&self.receive_line()).expect("JSON frame");
      if message["id"].as_u64() == Some(id) {
        return message;
      }
    }
  }

  /// Returns the round-trip time and the tool payload. The clock stops before the client parses.
  fn call(&mut self, verb: &str, args: &Value) -> (f64, Value) {
    let start = Instant::now();
    self.send_call(verb, args);
    let line = self.receive_line();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    (
      elapsed,
      payload(&serde_json::from_str(&line).expect("JSON frame")),
    )
  }

  /// Like `call`, but follows a handoff until the operation ends. Without this, a search that takes
  /// more than 10 s would count as 10 s and keep running under the next sample.
  fn call_to_end(&mut self, verb: &str, args: &Value) -> (f64, Value) {
    let (mut total, mut result) = self.call(verb, args);
    while result["status"] == json!("running") || result["status"] == json!("continue") {
      let wait = json!({ "operationId": result["operationId"] });
      let (ms, next) = self.call("operation-wait", &wait);
      total += ms;
      result = next;
    }
    if result["operationId"].is_string() && result["result"].is_object() {
      result = result["result"].take();
    }
    (total, result)
  }
}

impl Drop for Client {
  fn drop(&mut self) {
    // Closing stdin is the normal shutdown path for a stdio server.
    drop(self.stdin.take());
    let _ = self.child.wait();
  }
}

fn payload(message: &Value) -> Value {
  let text = message["result"]["content"][0]["text"]
    .as_str()
    .unwrap_or_else(|| panic!("no tool payload in {message}"));
  serde_json::from_str(text).expect("tool payload is JSON")
}

/// Search payloads carry `kind` and `matches` in place of `ok` when they succeed.
fn succeeded(result: &Value) -> bool {
  result["ok"] == json!(true) || (result["kind"].is_string() && result["matches"].is_array())
}

fn strip_volatile(value: &mut Value) {
  match value {
    Value::Object(map) => {
      map.retain(|key, _| !VOLATILE_KEYS.contains(&key.as_str()));
      map.values_mut().for_each(strip_volatile);
    }
    Value::Array(items) => {
      items.iter_mut().for_each(strip_volatile);
      // Uncached searches run in parallel and return matches in no fixed order.
      items.sort_by_cached_key(Value::to_string);
    }
    _ => {}
  }
}

struct Case {
  name: &'static str,
  verb: &'static str,
  args: Value,
  /// Cold cases start a new server for each sample, so no in-process cache helps.
  cold: bool,
  /// The exact match count for a fixture search, so that an empty result cannot pass.
  matches: Option<usize>,
}

struct Fixture {
  tree: PathBuf,
  oversize: PathBuf,
  big_file: PathBuf,
}

/// Creates the corpus once and reuses it. The marker is written last, so an interrupted build is
/// not mistaken for a complete corpus.
fn prepare_fixture(root: &Path, smoke: bool) -> Fixture {
  let fixture = Fixture {
    tree: root.join("tree"),
    oversize: root.join("oversize"),
    big_file: root.join("big.txt"),
  };
  let marker = root.join("complete-v2");
  if marker.exists() {
    return fixture;
  }
  let _ = fs::remove_dir_all(root);
  let (packages, dirs, files, lines) = if smoke {
    (2, 2, 2, 200)
  } else {
    (20, 25, 10, 60_000)
  };

  for package in 0..packages {
    for dir in 0..dirs {
      let path = fixture.tree.join(format!("pkg{package}/src/mod{dir}"));
      fs::create_dir_all(&path).expect("create tree");
      for file in 0..files {
        let mut body = format!("pub fn item_{package}_{dir}_{file}() {{}}\n").repeat(60);
        if dir == 0 && file == 0 {
          body.push_str("// RARE_NEEDLE\n");
        }
        fs::write(path.join(format!("file{file}.rs")), body).expect("write source");
      }
    }
    // Build output: hidden from grep-code by .gitignore, visible to grep and find-files.
    let out = fixture.tree.join(format!("pkg{package}/target"));
    fs::create_dir_all(&out).expect("create target");
    let blob: Vec<u8> = (0..if smoke { 4_096 } else { 1_000_000 })
      .map(|i| (i % 251) as u8)
      .collect();
    fs::write(out.join("blob.bin"), blob).expect("write blob");
  }
  fs::write(fixture.tree.join(".gitignore"), "target/\n").expect("write .gitignore");

  // 80 text files of 1.9 MB pass the 2 MiB per-file limit but exceed the 128 MiB cache budget, so
  // this root forces the uncached fallback without the cost of creating 25,000 files.
  fs::create_dir_all(&fixture.oversize).expect("create oversize");
  let chunk =
    "filler text for the oversize corpus\n".repeat(if smoke { 1 } else { 1_900_000 / 36 });
  for i in 0..if smoke { 2 } else { 80 } {
    fs::write(fixture.oversize.join(format!("part{i}.txt")), &chunk).expect("write part");
  }

  let big: String = (0..lines)
    .map(|i| format!("line {i} of the large file\n"))
    .collect();
  fs::write(&fixture.big_file, big).expect("write big file");
  fs::write(marker, "").expect("write marker");
  fixture
}

fn cases(fixture: &Fixture, smoke: bool) -> Vec<Case> {
  let me = std::env::current_exe().expect("current exe");
  let tree = &fixture.tree;
  let line = if smoke { 100 } else { 40_000 };
  let warm = |name, verb, args| Case {
    name,
    verb,
    args,
    cold: false,
    matches: None,
  };
  let cold = |name, verb, args| Case {
    name,
    verb,
    args,
    cold: true,
    matches: None,
  };
  let found = |count, case: Case| Case {
    matches: Some(count),
    ..case
  };
  let (packages, dirs) = if smoke { (2, 2) } else { (20, 25) };
  let rare = json!({ "root": tree, "query": "RARE_NEEDLE" });
  let find = json!({ "root": tree, "glob": "**/file0.rs" });
  let slice = json!({ "path": fixture.big_file, "startLine": line, "count": 50 });
  vec![
    warm(
      "schema/atrium-verb",
      "schema",
      json!({ "tool": "atrium-grep" }),
    ),
    warm(
      "schema/executable",
      "schema",
      json!({ "tool": env!("CARGO_BIN_EXE_atrium") }),
    ),
    warm("schema/large", "schema", json!({ "tool": me })),
    warm(
      "run/noop",
      "run",
      json!({ "tool": me, "args": ["--child-noop"] }),
    ),
    warm("read/slice", "read", slice.clone()),
    cold("read/slice-cold", "read", slice),
    found(
      packages * dirs,
      warm("find-files/tree", "find-files", find.clone()),
    ),
    found(
      packages * dirs,
      cold("find-files/tree-cold", "find-files", find),
    ),
    found(packages, warm("grep/tree", "grep", rare.clone())),
    found(packages, cold("grep/tree-cold", "grep", rare.clone())),
    found(
      packages,
      warm(
        "grep/tree-code-glob",
        "grep",
        json!({ "root": tree, "query": "RARE_NEEDLE", "glob": "**/*.rs" }),
      ),
    ),
    found(
      0,
      warm(
        "grep/oversize",
        "grep",
        json!({ "root": fixture.oversize, "query": "RARE_NEEDLE" }),
      ),
    ),
    found(packages, warm("grep-code/tree", "grep-code", rare.clone())),
    found(
      packages,
      warm(
        "grep-code/regex",
        "grep-code",
        json!({ "root": tree, "query": "RARE_\\w+", "regex": true }),
      ),
    ),
    found(packages, cold("grep-code/tree-cold", "grep-code", rare)),
  ]
}

/// Search cases for a real directory. Fixtures cannot reproduce the size and shape of every repo.
fn root_cases(root: &str, query: &str) -> Vec<Case> {
  let content = json!({ "root": root, "query": query });
  // `all` keeps the scope equal to builds that did not skip generated folders.
  let find = json!({ "root": root, "glob": "**/package.json", "all": true });
  let mut cases = Vec::new();
  for (cold, names) in [
    (
      true,
      [
        "find-files/root-cold",
        "grep/root-cold",
        "grep-code/root-cold",
      ],
    ),
    (false, ["find-files/root", "grep/root", "grep-code/root"]),
  ] {
    let calls = [
      ("find-files", &find),
      ("grep", &content),
      ("grep-code", &content),
    ];
    for (name, (verb, args)) in names.into_iter().zip(calls) {
      cases.push(Case {
        name,
        verb,
        args: args.clone(),
        cold,
        matches: None,
      });
    }
  }
  cases
}

struct Build {
  label: &'static str,
  exe: PathBuf,
}

type Samples = BTreeMap<String, BTreeMap<&'static str, Vec<f64>>>;

/// Measures `operation-wait` and `operation-cancel`. The handoff to an operation is a fixed 10 s,
/// so all servers wait at the same time. The timed calls that follow run one at a time.
fn measure_operations(builds: &[Build], samples: &mut Samples) {
  let me = std::env::current_exe().expect("current exe");
  let args = json!({ "tool": me, "args": ["--child-tree"] });
  let mut waiting = Vec::new();
  for _ in 0..OPERATION_SERVERS {
    for build in builds {
      let mut client = Client::start(&build.exe);
      for _ in 0..OPERATIONS_PER_SERVER {
        client.send_call("run", &args);
      }
      waiting.push((build.label, client));
    }
  }
  for (label, client) in &mut waiting {
    let mut ids = Vec::new();
    for _ in 0..OPERATIONS_PER_SERVER {
      let message = serde_json::from_str(&client.receive_line()).expect("JSON frame");
      let handle = payload(&message);
      ids.push(
        handle["operationId"]
          .as_str()
          .expect("operationId")
          .to_string(),
      );
    }
    for id in ids {
      let args = json!({ "operationId": id });
      let (ms, result) = client.call("operation-cancel", &args);
      assert_eq!(result["cancelled"], json!(true), "cancel failed: {result}");
      record(samples, "operation-cancel/running", label, ms);
      let (ms, result) = client.call("operation-wait", &args);
      assert_eq!(
        result["status"],
        json!("cancelled"),
        "wait failed: {result}"
      );
      record(samples, "operation-wait/terminal", label, ms);
    }
  }
}

fn record(samples: &mut Samples, case: &str, label: &'static str, ms: f64) {
  samples
    .entry(case.to_string())
    .or_default()
    .entry(label)
    .or_default()
    .push(ms);
}

fn median(values: &[f64]) -> f64 {
  let mut sorted = values.to_vec();
  sorted.sort_by(f64::total_cmp);
  sorted[sorted.len() / 2]
}

/// Children that the `run` and operation cases start. They need no tool beyond this binary.
fn run_as_child(mode: &str) -> bool {
  match mode {
    "--child-noop" => true,
    // The `schema` verb starts its target with this argument. The reply is about 150 KB, which is
    // the size of the largest schema in daily use (`sd schema`, 160 KB).
    "schema" => {
      let command = json!({ "name": "command", "flags": ["-a", "-b"], "summary": "Do one thing." });
      println!("{}", json!({ "commands": vec![command; 2_000] }));
      true
    }
    "--child-sleep" => {
      thread::sleep(Duration::from_secs(60));
      true
    }
    // A parent with one child, so that cancel must end a process tree.
    "--child-tree" => {
      let me = std::env::current_exe().expect("current exe");
      let _ = Command::new(me).arg("--child-sleep").status();
      true
    }
    _ => false,
  }
}

fn main() -> ExitCode {
  let args: Vec<String> = std::env::args().skip(1).collect();
  if args.first().is_some_and(|mode| run_as_child(mode)) {
    return ExitCode::SUCCESS;
  }
  let option = |name: &str| {
    let at = args.iter().position(|a| a == name)?;
    Some(
      args
        .get(at + 1)
        .unwrap_or_else(|| panic!("{name} needs a value"))
        .clone(),
    )
  };
  let smoke = !args.iter().any(|a| a == "--bench");
  if smoke {
    // The smoke run takes less than 1 s. A server that never answers must not block CI.
    thread::spawn(|| {
      thread::sleep(Duration::from_secs(120));
      eprintln!("The smoke run did not end within 120 s.");
      std::process::exit(1);
    });
  }
  let only = option("--only");
  let selected = |name: &str| {
    only
      .as_deref()
      .is_none_or(|o| o.split(',').any(|part| name.contains(part)))
  };
  let number = |name: &str, default: usize| {
    option(name).map_or(default, |v| {
      v.parse()
        .unwrap_or_else(|_| panic!("{name} needs a number"))
    })
  };
  let rounds = if smoke { 1 } else { number("--rounds", 6) };
  let iterations = if smoke { 1 } else { number("--iterations", 10) };

  let mut builds = Vec::new();
  if let Some(exe) = option("--baseline") {
    builds.push(Build {
      label: "baseline",
      exe: PathBuf::from(exe),
    });
  }
  builds.push(Build {
    label: "current",
    exe: PathBuf::from(env!("CARGO_BIN_EXE_atrium")),
  });

  let corpus = if smoke { "verbs-smoke" } else { "verbs-full" };
  let fixture = prepare_fixture(&Path::new(env!("CARGO_TARGET_TMPDIR")).join(corpus), smoke);
  let root = option("--root");
  let query = option("--query").unwrap_or_else(|| "zz_no_such_needle".to_string());
  let all_cases = match &root {
    Some(root) => root_cases(root, &query),
    None => cases(&fixture, smoke),
  };
  let cases: Vec<Case> = all_cases.into_iter().filter(|c| selected(c.name)).collect();
  let started = Instant::now();
  let mut samples = Samples::new();
  let mut expected: BTreeMap<&str, Value> = BTreeMap::new();
  let mut mismatches = Vec::new();

  for round in 0..rounds {
    // Alternate the order so that drift in machine load affects both builds equally.
    let mut order: Vec<&Build> = builds.iter().collect();
    if round % 2 == 1 {
      order.reverse();
    }
    for build in order {
      let mut shared = Client::start(&build.exe);
      for case in &cases {
        if !case.cold {
          shared.call_to_end(case.verb, &case.args);
        }
        for _ in 0..if case.cold { 1 } else { iterations } {
          let (ms, mut result) = if case.cold {
            Client::start(&build.exe).call_to_end(case.verb, &case.args)
          } else {
            shared.call_to_end(case.verb, &case.args)
          };
          assert!(
            succeeded(&result),
            "{} failed: {}",
            case.name,
            result["error"]
          );
          if let Some(count) = case.matches {
            let actual = result["matches"].as_array().map(Vec::len);
            assert_eq!(actual, Some(count), "{} match count", case.name);
          }
          record(&mut samples, case.name, build.label, ms);
          strip_volatile(&mut result);
          if expected.entry(case.name).or_insert_with(|| result.clone()) != &result
            && !mismatches.contains(&case.name)
          {
            mismatches.push(case.name);
          }
        }
      }
    }
  }
  if !smoke && root.is_none() && selected("operation-cancel/running") {
    measure_operations(&builds, &mut samples);
  }

  let mut report = Vec::new();
  for (name, by_build) in &samples {
    let current = median(&by_build["current"]);
    let mut entry =
      json!({ "name": name, "medianMs": current, "samples": by_build["current"].len() });
    let mut line = format!("{name:<26} current {current:>9.3} ms");
    if let Some(values) = by_build.get("baseline") {
      let baseline = median(values);
      entry["baselineMedianMs"] = json!(baseline);
      line += &format!(
        "   baseline {baseline:>9.3} ms   {:>6.2}x",
        baseline / current
      );
    }
    report.push(entry);
    if !smoke {
      println!("{line}");
    }
  }
  if let Some(path) = option("--json") {
    let body = json!({ "elapsedMs": started.elapsed().as_millis() as u64, "cases": report });
    fs::write(&path, format!("{body:#}\n")).expect("write report");
  }
  if !mismatches.is_empty() {
    eprintln!(
      "Results are not identical across samples or builds: {}",
      mismatches.join(", ")
    );
    return ExitCode::FAILURE;
  }
  ExitCode::SUCCESS
}
