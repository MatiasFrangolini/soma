use crate::{ipc, jobs::Jobs, model::Store};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn flag(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|a| a[0] == name && !a[1].starts_with("--"))
        .map(|a| a[1].clone())
}

// Reject malformed Soma options before contacting (or starting) the owner.
// Maven's own arguments, including --help, start only after the separator.
pub fn validate(args: &[String]) -> Result<(), String> {
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let options = &args[..split];
    let operation = options.first().map(String::as_str).unwrap_or("list");
    let (values, switches): (&[&str], &[&str]) = match operation {
        "submit" => (&["--path", "--config", "--kind", "--timeout", "--data-dir"], &["--wait", "--summary", "--serial"]),
        "status" | "wait" => (&["--job", "--timeout", "--data-dir"], &["--summary"]),
        "logs" => (&["--job", "--tail", "--after", "--contains", "--data-dir"], &[]),
        "release" => (&["--job", "--participant", "--data-dir"], &[]),
        "cancel" => (&["--job", "--data-dir"], &["--force"]),
        "configs" => (&["--path", "--data-dir"], &[]),
        "list" => (&["--path", "--state", "--limit", "--data-dir"], &["--summary", "--history"]),
        "doctor" => (&["--path", "--config", "--require", "--data-dir"], &[]),
        "config-clone" => (&["--path", "--from", "--to", "--env-file", "--to-data-dir", "--data-dir"], &[]),
        _ => return Err("Comando jobs desconocido; usá help".into()),
    };
    let mut i = usize::from(!options.is_empty());
    while i < options.len() {
        let name = options[i].as_str();
        if switches.contains(&name) { i += 1; continue; }
        if !values.contains(&name) { return Err(format!("Opción desconocida: {name}")); }
        if i + 1 == options.len() || options[i + 1].starts_with('-') {
            return Err(format!("Falta el valor de {name}"));
        }
        if matches!(name, "--timeout" | "--tail" | "--limit") && options[i + 1].parse::<u64>().is_err() {
            return Err(format!("{name} requiere un entero no negativo"));
        }
        i += 2;
    }
    if operation == "logs" && flag(options, "--after").is_some() && flag(options, "--tail").is_some() {
        return Err("--after consume datos nuevos; no se combina con --tail".into());
    }
    if flag(options, "--state").is_some_and(|value| !value.split(',').all(|state| matches!(state,
        "preparing" | "queued" | "waiting_checkout" | "waiting_resources" | "running" | "cancelling" |
        "completed" | "failed" | "cancelled" | "interrupted" | "invalidated"))) {
        return Err("--state requiere estados de trabajo separados por coma".into());
    }
    if flag(options, "--require").is_some_and(|value| value != "docker") {
        return Err("--require admite docker".into());
    }
    let required: &[&str] = match operation {
        "submit" | "configs" | "doctor" => &["--path"],
        "config-clone" => &["--path", "--from", "--to"],
        "status" | "wait" | "logs" | "cancel" => &["--job"],
        "release" => &["--job", "--participant"],
        _ => &[],
    };
    for name in required {
        if flag(options, name).is_none() { return Err(format!("Falta {name}")); }
    }
    if operation == "submit" && (split == args.len() || split + 1 == args.len()) {
        return Err("Indicá los argumentos Maven después de --".into());
    }
    if operation != "submit" && split != args.len() {
        return Err("El separador -- solo se admite en jobs submit".into());
    }
    Ok(())
}

#[cfg(test)]
mod argument_tests {
    use super::validate;

    #[test]
    fn maven_options_after_separator_are_not_soma_options() {
        let args = ["submit", "--path", "checkout", "--", "--help"]
            .into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert!(validate(&args).is_ok());
    }

    #[test]
    fn validates_cancel_and_serial_options() {
        let cancel = ["cancel", "--job", "job-1"]
            .into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert!(validate(&cancel).is_ok());
        let cancel_force = ["cancel", "--job", "job-1", "--force"]
            .into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert!(validate(&cancel_force).is_ok());
        let submit_serial = ["submit", "--path", "checkout", "--serial", "--", "test"]
            .into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert!(validate(&submit_serial).is_ok());
    }
}
fn call(store: &Store, request: &Value, open: bool) -> Result<Value, ipc::RequestError> {
    if open {
        ipc::request_or_launch(store, request)
    } else {
        ipc::request(store, request)
    }
}
fn status(store: &Store, id: &str) -> Value {
    call(store, &json!({"command":"job_status","job":id}), false)
        .unwrap_or_else(|e| if e.is_absent() { Jobs::offline(store, id, None) } else { e.response() })
}
fn observe_until(store: &Store, id: &str, phase: &str, deadline: Instant, summary: bool) -> Value {
    let mut observer = None;
    let mut backoff = Duration::from_millis(100);
    loop {
        let request = json!({"command":"job_status", "job":id, "until":phase,"summary":summary});
        let value = call(store, &request, false).unwrap_or_else(|e|
            if e.is_absent() { Jobs::offline(store, id, None) } else { e.response() });
        let state = value["job"]["state"].as_str();
        // An older owner returns the full record and ignores the extra field.
        let pending = value["pending"] == true || (value["historical"] != true &&
            state.is_some_and(|state| if phase == "prepared" { state == "preparing" }
                else { matches!(state,"preparing"|"queued"|"waiting_checkout"|"waiting_resources"|"running"|"cancelling") }));
        if !pending || value["ok"] != true { return value; }
        if observer.is_none() {
            if let Some(pid) = value["owner"]["pid"].as_u64() {
                observer = Some(crate::lifecycle::Observer::new(&store.home, pid as u32));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return status(store, id); }
        if value["signal"] == true {
            let job = value["job_id"].as_str().unwrap_or(id);
            let owner = value["owner"]["pid"].as_u64().unwrap_or(0);
            if crate::job_signal::wait(owner, job, phase, remaining.min(Duration::from_secs(5))) { continue; }
        }
        std::thread::sleep(remaining.min(backoff));
        backoff = (backoff * 2).min(Duration::from_secs(1));
    }
}
fn wait(store: &Store, id: &str, timeout: u64, summary: bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let response = observe_until(store, id, "finished", deadline, summary);
    if response["ok"] != true || response["verdict"].is_string() {
        return response;
    }
    if response["owner_unavailable"] == true {
        return json!({"ok":false,"code":"interrupted","error":"El dueño no está disponible; el resultado final no fue registrado","job":response["job"]});
    }
    if matches!(
        response["job"]["state"].as_str(),
        Some("completed" | "failed" | "cancelled" | "invalidated" | "interrupted")
    ) {
        return crate::job_output::outcome(response);
    }
    json!({"ok":false,"code":"timeout","job_id":response["job_id"],"error":"La espera terminó; la participación y el trabajo siguen activos","job":response["job"]})
}
pub fn run(store: &Store, args: &[String]) -> Value {
    let response = execute(store, args);
    let options = &args[..args.iter().position(|arg| arg == "--").unwrap_or(args.len())];
    if options.iter().any(|arg| arg == "--summary") {
        crate::job_output::summary(response)
    } else { response }
}
fn execute(store: &Store, args: &[String]) -> Value {
    if let Err(error) = validate(args) { return crate::error(error); }
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let options = &args[..split];
    let timeout = flag(options, "--timeout")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(600)
        .clamp(1, 3600);
    let operation = options.first().map(String::as_str).unwrap_or("list");
    let summary = options.iter().any(|arg| arg == "--summary");
    let id = flag(options, "--job").unwrap_or_default();
    match operation {
        "submit" => {
            let Some(directory) = flag(options, "--path") else { return crate::error("Falta --path del checkout exacto"); };
            let maven_args = args.get(split+1..).unwrap_or_default();
            if let Some(error) = crate::jobs::split_property(maven_args) { return error; }
            let request = json!({"command":"job_submit","request":{
                "directory":directory,"config":flag(options,"--config").unwrap_or_else(||"tests".into()),
                "kind":flag(options,"--kind").unwrap_or_else(||"test".into()),
                "serial":options.iter().any(|a| a == "--serial"),"args":maven_args}});
            let submitted = match call(store, &request, true) { Ok(value)=>value, Err(e)=>return e.response() };
            if submitted["ok"] != true { return submitted; }
            let Some(requested) = submitted["job_id"].as_str() else { return crate::error("Falta identidad de trabajo"); };
            let deadline = Instant::now() + Duration::from_secs(timeout);
            let prepared = observe_until(store, requested, "prepared", deadline, false);
            if prepared["ok"] != true {
                let mut result = prepared;
                result["accepted_job_id"] = submitted["job_id"].clone();
                result["participant_id"] = submitted["participant_id"].clone();
                return result;
            }
            if options.iter().any(|a|a == "--wait") {
                let canonical = prepared["job_id"].as_str().unwrap_or(requested);
                let mut result = wait(store, canonical, timeout, summary);
                result["job_id"] = canonical.into();
                result["participant_id"] = submitted["participant_id"].clone();
                return result;
            }
            if options.iter().any(|a|a == "--summary") {
                let mut result = prepared.clone();
                result["participant_id"] = submitted["participant_id"].clone();
                result["deduplicated"] = json!(prepared["job_id"].as_str().is_some_and(|id| id != requested));
                return result;
            }
            json!({"ok":true,"job_id":prepared["job_id"].as_str().unwrap_or(requested),
                "participant_id":submitted["participant_id"],"deduplicated":prepared["job_id"].as_str().is_some_and(|id|id!=requested),
                "state":prepared["job"]["state"]})
        }
        "status" if !id.is_empty() => call(store, &json!({"command":"job_status","job":id,"summary":summary}), false)
            .unwrap_or_else(|e| if e.is_absent() { Jobs::offline(store, &id, None) } else { e.response() }),
        "wait" if !id.is_empty() => wait(store, &id, timeout, summary),
        "logs" if !id.is_empty() => {
            let request = json!({"command":"job_logs","job":id,
                "tail":flag(options,"--tail").and_then(|s|s.parse::<u64>().ok()),
                "after":flag(options,"--after"),"contains":flag(options,"--contains")});
            call(store, &request, false)
                .unwrap_or_else(|e| if e.is_absent() { Jobs::offline_logs(store,&id,&request) } else { e.response() })
        }
        "release" if !id.is_empty() => {
            let Some(participant) = flag(options,"--participant") else { return crate::error("Falta --participant; cancelar requiere tu propia participación"); };
            call(store,&json!({"command":"job_release","job":id,"participant":participant}),false).unwrap_or_else(|e|e.response())
        }
        "cancel" if !id.is_empty() => {
            let force = options.iter().any(|arg| arg == "--force");
            call(store,&json!({"command":"job_cancel","job":id,"force":force}),false).unwrap_or_else(|e|e.response())
        }
        "configs" => {
            let Some(path) = flag(options,"--path") else { return crate::error("Falta --path"); };
            let result = store.project_at(std::path::Path::new(&path)).and_then(|id|store.load().map(|s|(id,s)));
            match result {
                Ok((id, settings)) => {
                    let project = settings.projects.iter().find(|p|p.id == id).unwrap();
                    json!({"ok":true,"project":id,"configs":project.test_configs.iter().map(|c|
                        json!({"id":c.id,"name":c.name,"jdk":c.jdk,"env_file":c.env_file,
                            "parallel_safe":c.parallel_safe,"max_forks":c.max_forks,
                            "override_names":c.env.keys().collect::<Vec<_>>()})
                        ).collect::<Vec<_>>()})
                }
                Err(error) => crate::error(error),
            }
        }
        "doctor" => crate::test_profiles::doctor(store, std::path::Path::new(&flag(options,"--path").unwrap()),
            &flag(options,"--config").unwrap_or_else(||"tests".into()), flag(options,"--require").is_some()),
        "config-clone" => crate::test_profiles::clone_config(store,
            std::path::Path::new(&flag(options,"--path").unwrap()), &flag(options,"--from").unwrap(),
            &flag(options,"--to").unwrap(),flag(options,"--env-file").as_deref(),
            flag(options,"--to-data-dir").as_deref().map(std::path::Path::new)).unwrap_or_else(crate::error),
        "list" => list(store, options),
        _ => crate::error("Usá jobs submit/configs/list/status/wait/logs/release/cancel; status/wait/logs/release/cancel requieren --job ID"),
    }
}

fn list(store: &Store, options: &[String]) -> Value {
    let summary = options.iter().any(|arg| arg == "--summary");
    let history = options.iter().any(|arg| arg == "--history");
    let maximum = (crate::job_history::LIMIT + crate::jobs::HISTORY + crate::jobs::PENDING) as u64;
    let limit = flag(options,"--limit").and_then(|n| n.parse::<u64>().ok()).unwrap_or(maximum).min(maximum) as usize;
    let path = if let Some(directory) = flag(options, "--path") {
        let path = std::path::Path::new(&directory);
        let absolute = std::fs::canonicalize(path).or_else(|_| std::path::absolute(path));
        let path = match absolute { Ok(path) => crate::model::plain(path).to_string_lossy().to_lowercase(),
            Err(_) => return crate::error("No se pudo resolver --path") };
        Some(path)
    } else { None };
    let query = json!({"command":"job_list","summary":summary,"states":flag(options,"--state"),
        "path":path,"limit":(!history).then_some(limit)});
    let mut response = call(store,&query,false)
        .unwrap_or_else(|e| if e.is_absent() { Jobs::offline_list(store) } else { e.response() });
    if response["ok"] != true { return response; }
    let mut jobs = response["jobs"].as_array().cloned().unwrap_or_default();
    if history {
        let current = jobs.iter().filter_map(|job| job["job_id"].as_str()).map(str::to_owned).collect::<std::collections::BTreeSet<_>>();
        let records = match crate::job_history::records(store) {
            Ok(records) => records,
            Err(error) => return json!({"ok":false,"code":"history_unavailable","error":error,"next_action":"repair_history_storage"}),
        };
        for record in records {
            if record.canonical_job_id.is_none() && !current.contains(&record.job_id) {
                let mut value = json!(record);
                value["archived"] = json!(true);
                value["historical"] = json!(true);
                value["details_retained"] = json!(false);
                value["logs_retained"] = json!(false);
                jobs.push(value);
            }
        }
        response["archive_limit"] = json!(crate::job_history::LIMIT);
        response["archive_max_bytes"] = json!(crate::job_history::BYTES);
        response["archive_max_age_days"] = json!(30);
    }
    if let Some(path) = path {
        jobs.retain(|job| job["directory"].as_str().is_some_and(|directory| directory.to_lowercase() == path));
    }
    if let Some(states) = flag(options, "--state") {
        jobs.retain(|job| job["state"].as_str().is_some_and(|state| states.split(',').any(|wanted| wanted == state)));
    }
    jobs.sort_by(|a,b| b["created_at_ms"].as_u64().cmp(&a["created_at_ms"].as_u64())
        .then_with(|| a["job_id"].as_str().cmp(&b["job_id"].as_str())));
    let matched = if history { jobs.len() } else { response["filtered_matched"].as_u64().map_or(jobs.len(),|n| n as usize) };
    response.as_object_mut().unwrap().remove("filtered_matched");
    jobs.truncate(limit);
    if summary {
        jobs = jobs.into_iter().map(|job| {
            if job["verdict"].is_string() { return job; }
            let mut compact = crate::job_output::compact(&job);
            if response["owner_unavailable"] == true && compact["verdict"] == "pending" {
                compact["verdict"] = json!("unknown");
                compact["next_action"] = json!("inspect_then_resubmit");
            }
            for key in ["participants", "archived", "historical", "details_retained", "logs_retained"] {
                if let Some(value) = job.get(key) { compact[key] = value.clone(); }
            }
            compact
        }).collect();
    }
    response["jobs"] = json!(jobs);
    response["matched"] = json!(matched);
    response["limit"] = json!(limit);
    response["has_more"] = json!(matched > limit);
    response
}
