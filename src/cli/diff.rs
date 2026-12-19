use super::{METRICS, Result, metric, system_field};
use serde_json::{Number, Value, json};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs::File,
    io::{self, BufReader, Read, Write},
};

pub(super) fn run(args: &[OsString], out: &mut impl Write) -> Result<()> {
    const USAGE: &str = "Usage: raster diff [--json] BEFORE AFTER (use - once for stdin)";
    let json = args.iter().any(|arg| arg == "--json");
    let mut paths = args.iter().filter(|arg| *arg != "--json");
    let (Some(before), Some(after)) = (paths.next(), paths.next()) else {
        return Err(USAGE.into());
    };
    if args.len() != 2 + usize::from(json)
        || before == "-" && after == "-"
        || [before, after]
            .iter()
            .any(|p| p.as_encoded_bytes().starts_with(b"--"))
    {
        return Err(USAGE.into());
    }
    let result = compare(&read(before)?, &read(after)?)?;
    if json {
        writeln!(out, "{result}")?;
    } else if result.get("exit_code").is_some() {
        line(&result, out)?;
    } else {
        writeln!(out, "{}", result["device"])?;
        if let Some(system) = result.get("system") {
            line(system, out)?;
        }
        if let Some(rows) = result["rows"].as_array() {
            writeln!(
                out,
                "{} matched by {}  {} before only  {} after only",
                rows.len(),
                result["by"],
                result["before_only"],
                result["after_only"]
            )?;
            for row in rows {
                line(row, out)?;
            }
        }
    }
    Ok(())
}

fn read(path: &OsString) -> Result<Value> {
    let input: Box<dyn Read> = if path == "-" {
        Box::new(io::stdin().lock())
    } else {
        Box::new(File::open(path).map_err(|e| format!("{path:?}: {e}"))?)
    };
    Ok(serde_json::from_reader(BufReader::new(input))
        .map_err(|e| format!("Expected one Raster JSON object in {path:?}: {e}"))?)
}

fn line(record: &Value, out: &mut impl Write) -> Result<()> {
    for (i, (key, value)) in record.as_object().unwrap().iter().enumerate() {
        if i > 0 {
            write!(out, "  ")?;
        }
        write!(out, "{key} ")?;
        match value {
            Value::Array(pair) => write!(out, "{} → {}", pair[0], pair[1])?,
            Value::Null => write!(out, "—")?,
            Value::Number(n) if key != "pid" => {
                if n.is_f64() {
                    write!(out, "{:+.6}", n.as_f64().unwrap())?;
                } else {
                    write!(out, "{:+}", n.as_i128().unwrap())?;
                }
            }
            _ => write!(out, "{value}")?,
        }
    }
    writeln!(out)?;
    Ok(())
}

fn known_metric(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| METRICS.iter().any(|m| s == m.label().to_lowercase()))
}

fn validate(record: &Value, kind: &str) -> Result<()> {
    let fields = record.as_object().ok_or("Expected a Raster record")?;
    let budget = fields.contains_key("max_memory_bytes") && fields.contains_key("over_budget");
    if fields.is_empty() || kind == "run" && fields.len() != 5 + 2 * usize::from(budget) {
        return Err("Incomplete Raster record".into());
    }
    for (key, value) in fields {
        let key = key.as_str();
        let valid = match kind {
            "run" => match key {
                "exit_code" => value.as_u64().is_some_and(|code| code <= 255),
                "wall_seconds" | "user_seconds" | "system_seconds" => {
                    value.as_f64().is_some_and(|n| n >= 0.)
                }
                "peak_rss_bytes" => value.is_u64(),
                "max_memory_bytes" => budget && value.is_u64(),
                "over_budget" => budget && value.is_boolean(),
                _ => false,
            },
            _ if metric(key).is_some() || kind == "system" && system_field(key) => {
                value.is_null()
                    || match key {
                        "memory_pressure" => value.is_string(),
                        "gpu_pct" if kind == "system" => value.as_u64().is_some_and(|n| n <= 100),
                        "cpu_pct" | "gpu_pct" => value.as_f64().is_some_and(|n| n >= 0.),
                        _ => value.is_u64(),
                    }
            }
            "system" => false,
            _ => match key {
                "name" => value.is_string(),
                "path" => kind == "path" && value.is_string(),
                "pid" => kind == "pid" && value.is_u64(),
                "processes" => value.is_u64(),
                "partial" => value.as_array().is_some_and(|p| p.iter().all(known_metric)),
                _ => false,
            },
        };
        if !valid {
            return Err(format!("Invalid Raster field {key:?}").into());
        }
    }
    Ok(())
}

fn same_fields(a: &Value, b: &Value) -> bool {
    let has_fields = |a: &Value, b: &Value| {
        a.as_object()
            .unwrap()
            .keys()
            .all(|key| key == "partial" || b.get(key).is_some())
    };
    has_fields(a, b) && has_fields(b, a)
}

fn partial(record: &Value, key: &str) -> bool {
    record["partial"]
        .as_array()
        .is_some_and(|p| metric(key).is_some_and(|m| p.contains(&m.label().to_lowercase().into())))
}

fn changes(a: &Value, b: &Value) -> Result<Value> {
    let mut result = json!({});
    for (key, old) in a.as_object().unwrap() {
        let new = &b[key];
        result[key] = match key.as_str() {
            "partial" | "max_memory_bytes" | "over_budget" => continue,
            "pid" | "name" | "path" => new.clone(),
            _ if old.is_null() || new.is_null() || partial(a, key) || partial(b, key) => {
                Value::Null
            }
            "exit_code" | "memory_pressure" => json!([old, new]),
            _ => match (old.as_u64(), new.as_u64()) {
                (Some(x), Some(y)) => Number::from_i128(i128::from(y) - i128::from(x))
                    .ok_or("Change out of range")?
                    .into(),
                _ => (new.as_f64().unwrap() - old.as_f64().unwrap()).into(),
            },
        };
    }
    Ok(result)
}

fn compare(a: &Value, b: &Value) -> Result<Value> {
    if a.get("exit_code").is_some() || b.get("exit_code").is_some() {
        validate(a, "run")?;
        validate(b, "run")?;
        return changes(a, b);
    }
    let top = a.get("rows").is_some();
    let system = a.get("system").is_some();
    for frame in [a, b] {
        if frame.get("peak_samples").is_some() || frame.get("delta_seconds").is_some() {
            return Err("Use ordinary top snapshots without windows".into());
        }
        if frame["device"].as_str().is_none_or(str::is_empty)
            || frame["device"] != a["device"]
            || !frame["timestamp"].is_u64()
            || frame.get("rows").is_some() != top
            || frame.get("system").is_some() != system
            || frame["by"] != a["by"]
            || (!top && !system)
            || top && !known_metric(&frame["sort"])
            || frame.as_object().unwrap().len() != 2 + usize::from(system) + 3 * usize::from(top)
        {
            return Err(
                "Expected two matching status or top snapshots from the same device".into(),
            );
        }
        if system {
            validate(&frame["system"], "system")?;
        }
    }
    let mut result = json!({"device":a["device"]});
    if system {
        if !same_fields(&a["system"], &b["system"]) {
            return Err("Use the same fields in both snapshots".into());
        }
        result["system"] = changes(&a["system"], &b["system"])?;
    }
    if top {
        let id = match a["by"].as_str() {
            Some("app") => "name",
            Some("process") => "pid",
            Some("project") => "path",
            _ => return Err("Invalid top grouping".into()),
        };
        let before = a["rows"].as_array().ok_or("Expected top rows")?;
        let after = b["rows"].as_array().ok_or("Expected top rows")?;
        let first = before.first().or_else(|| after.first());
        let mut old = HashMap::new();
        let mut seen = HashMap::new();
        for (rows, index) in [(before, &mut old), (after, &mut seen)] {
            for row in rows {
                validate(row, id)?;
                if row.get(id).is_none() || row[id] == "" || index.insert(&row[id], row).is_some() {
                    return Err(format!("Each top row needs a unique {id}").into());
                }
                if !same_fields(first.unwrap(), row) {
                    return Err("Use the same fields in both snapshots".into());
                }
            }
        }
        let mut rows = Vec::new();
        for row in after {
            if let Some(prev) = old.get(&row[id])
                && prev["name"] == row["name"]
            {
                rows.push(changes(prev, row)?);
            }
        }
        result["by"] = a["by"].clone();
        result["before_only"] = (before.len() - rows.len()).into();
        result["after_only"] = (after.len() - rows.len()).into();
        result["rows"] = rows.into();
    }
    Ok(result)
}

#[test]
fn top_matches_groups_and_preserves_incomplete_counters() {
    use super::{Query, Sample};
    let sample = |at: u64, name: &str, memory: u64, disk: Value| {
        let raw = json!({
            "uptime":at, "cores":2, "ram":4096, "used":memory, "cpu":[at,at],
            "processes":[
                [1,"shared",1,0,memory,[at,at],true],
                [2,"shared",1,0,10,disk,true],
                [3,name,1,0,100,[0,0],true]
            ]
        });
        Sample::remote(raw.to_string().as_bytes()).unwrap()
    };
    let query = Query::parse(true, &["--json"]).unwrap();
    let baseline = sample(1, "first", 120, json!([0, 0]));
    let frame = |current: Sample| {
        let mut out = Vec::new();
        let report = current.report_by(Some(&baseline), query.by);
        query.write(&report, None, &[], &mut out).unwrap();
        serde_json::from_slice(&out).unwrap()
    };
    let a = frame(sample(2, "first", 150, Value::Null));
    let mut b = frame(sample(3, "second", 120, json!([4, 4])));
    let diff = compare(&a, &b).unwrap();
    assert_eq!(diff["before_only"], 1);
    assert_eq!(diff["after_only"], 1);
    assert_eq!(diff["system"]["memory_bytes"], -30);
    assert_eq!(diff["rows"].as_array().unwrap().len(), 1);
    assert_eq!(diff["rows"][0]["memory_bytes"], -30);
    assert_eq!(diff["rows"][0].get("read_bps"), Some(&Value::Null));
    b["rows"][1] = b["rows"][0].clone();
    assert!(compare(&a, &b).is_err());
}

#[test]
fn gpu_diff_keeps_fractional_changes_and_ignores_partial_readings() {
    let frame = |gpu| {
        json!({"device":"local","timestamp":1,"by":"app","sort":"gpu",
        "rows":[{"name":"editor","gpu_pct":gpu}]})
    };
    let before = frame(1.5);
    let mut after = frame(4.75);
    assert_eq!(
        compare(&before, &after).unwrap()["rows"][0]["gpu_pct"],
        3.25
    );
    after["rows"][0]["partial"] = json!(["gpu"]);
    assert_eq!(
        compare(&before, &after).unwrap()["rows"][0]["gpu_pct"],
        Value::Null
    );
    assert!(compare(&before, &frame(-1.)).is_err());
}

#[test]
fn run_compares_costs_even_when_the_exit_code_or_budget_changes() {
    let a = json!({"exit_code":0, "wall_seconds":1.5, "user_seconds":0.5, "system_seconds":0.25,
        "peak_rss_bytes":9007199254740993u64});
    let mut b = json!({"exit_code":1, "wall_seconds":2, "user_seconds":0.25, "system_seconds":0.25,
        "peak_rss_bytes":9007199254740992u64, "max_memory_bytes":4096, "over_budget":true});
    let diff = compare(&a, &b).unwrap();
    assert_eq!(diff["peak_rss_bytes"], -1);
    assert_eq!(diff["wall_seconds"], 0.5);
    assert_eq!(diff["user_seconds"], -0.25);
    assert_eq!(diff["exit_code"], json!([0, 1]));
    b["wall_seconds"] = "oops".into();
    assert!(compare(&a, &b).is_err());
}
