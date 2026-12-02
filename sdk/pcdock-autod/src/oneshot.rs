use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pcdock_autod::backend::{Backend, FarmTarget, ReconnectBackend};
use pcdock_autod::runs::{RunOptions, Runs};
use pcdock_autod::store::{ScriptMeta, ScriptStore, MAX_SOURCE};
use serde_json::{json, Value};

use crate::Args;

pub fn run(config: &Args, file: &Path, junit: &Path, args: &Value, phones: &[u32]) -> i32 {
    let name = file.file_name().and_then(|s| s.to_str()).unwrap_or("Lua");
    let report = execute(config, file, name, args, phones).unwrap_or_else(|error| {
        eprintln!("{error}");
        json!({"status": "error", "error": error})
    });
    let xml = junit_xml(name, &report);
    if let Err(e) = std::fs::write(junit, xml) {
        eprintln!("JUnit {}: {e}", junit.display());
        return 1;
    }
    let status = report["status"].as_str().unwrap_or("error");
    println!("{name}: {status} ({})", junit.display());
    i32::from(!matches!(status, "ok" | "passed"))
}

fn execute(config: &Args, file: &Path, name: &str, args: &Value, phones: &[u32]) -> Result<Value, String> {
    let mut source = String::new();
    std::fs::File::open(file)
        .and_then(|file| file.take(MAX_SOURCE as u64 + 1).read_to_string(&mut source))
        .map_err(|e| format!("{}: {e}", file.display()))?;
    if source.len() > MAX_SOURCE {
        return Err("сценарий больше 1 МиБ".into());
    }
    let target = FarmTarget::parse(&config.farm)?;
    let token = config
        .farm_token
        .clone()
        .or_else(|| std::env::var("PCDOCK_FARM_TOKEN").ok())
        .filter(|token| !token.is_empty());
    let backend = ReconnectBackend::start(target, token, config.frame_fps);
    let data = config.data.join("one-shot");
    let _lock = crate::lock_data_dir(&data).map_err(|error| format!("{}: {error}", data.display()))?;
    let store = Arc::new(ScriptStore::open(&data).map_err(|e| e.to_string())?);
    let runs = Runs::new_with_limits(
        &data,
        store,
        backend.clone(),
        usize::from(config.lua_memory_mib) * 1024 * 1024,
        Duration::from_secs(config.run_timeout_secs),
    )?;
    let interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = interrupted.clone();
    use std::sync::atomic::Ordering::Relaxed;
    ctrlc::set_handler(move || stop.store(true, Relaxed)).map_err(|e| e.to_string())?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5) && !interrupted.load(Relaxed) {
        if backend.is_connected()
            && backend
                .phones()
                .iter()
                .any(|p| p.state == "ready" && (phones.is_empty() || phones.contains(&p.id)))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let recovery_started = Instant::now();
    while !interrupted.load(Relaxed) && runs.awaiting_recovery(phones) {
        if recovery_started.elapsed() >= Duration::from_secs(config.run_timeout_secs) {
            return Err("истёк срок ожидания восстановления настроек перед прогоном".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if interrupted.load(Relaxed) {
        return Err("прогон остановлен".into());
    }
    let meta = ScriptMeta {
        id: "one-shot".into(),
        name: name.into(),
        created_ms: 0,
        updated_ms: 0,
        size: source.len(),
    };
    let run = runs.start_source(
        meta,
        source,
        (!phones.is_empty()).then(|| phones.to_vec()),
        args.clone(),
        None,
        None,
        RunOptions::default(),
    )?;
    while !run.is_finished() && !interrupted.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(20));
    }
    runs.shutdown();
    runs.report(&run.id)
        .map(|value| value["report"].clone())
        .ok_or_else(|| format!("не удалось прочитать отчёт прогона {}", run.id))
}

fn escape_xml(value: &str) -> String {
    let mut xml = String::new();
    for c in value.chars() {
        match c {
            '&' => xml.push_str("&amp;"),
            '<' => xml.push_str("&lt;"),
            '>' => xml.push_str("&gt;"),
            '"' => xml.push_str("&quot;"),
            '\'' => xml.push_str("&apos;"),
            '\t' | '\n' | '\r' => {
                let _ = write!(xml, "&#{};", c as u32);
            }
            c if c >= ' ' && c != '\u{fffe}' && c != '\u{ffff}' => xml.push(c),
            _ => xml.push('\u{fffd}'),
        }
    }
    xml
}

fn junit_xml(name: &str, report: &Value) -> String {
    let mut cases: Vec<_> = report["top_level"]
        .as_object()
        .map(|_| report["top_level"].clone())
        .into_iter()
        .chain(report["tests"].as_array().into_iter().flatten().cloned())
        .collect();
    if let Some(error) = report["error"].as_str() {
        if !cases.iter().any(|case| case["status"] == report["status"]) {
            cases.push(json!({"name": name, "status": report["status"], "error": error}));
        }
    }
    let failures = cases.iter().filter(|case| case["status"] == "failed").count();
    let errors =
        cases.iter().filter(|case| matches!(case["status"].as_str(), Some("error" | "stopped"))).count();
    let seconds = |value: &Value| value["duration_ms"].as_u64().unwrap_or(0) as f64 / 1000.0;
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuite name=\"{}\" tests=\"{}\" failures=\"{failures}\" errors=\"{errors}\" time=\"{:.3}\">\n",
        escape_xml(name), cases.len(), seconds(report)
    );
    for case in cases {
        let _ = writeln!(
            xml,
            "  <testcase name=\"{}\" time=\"{:.3}\">",
            escape_xml(case["name"].as_str().unwrap_or(name)),
            seconds(&case)
        );
        let tag = match case["status"].as_str() {
            Some("failed") => Some("failure"),
            Some("error" | "stopped") => Some("error"),
            _ => None,
        };
        if let Some(tag) = tag {
            let message = escape_xml(case["error"].as_str().unwrap_or(if tag == "failure" {
                "проверки не прошли"
            } else {
                "прогон остановлен"
            }));
            let _ = writeln!(xml, "    <{tag} message=\"{message}\">{message}</{tag}>");
        }
        xml.push_str("  </testcase>\n");
    }
    xml.push_str("</testsuite>\n");
    xml
}
