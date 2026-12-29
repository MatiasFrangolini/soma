use crate::{
    engine::{Engine, LogBook, Status},
    model::{Config, RunSpec, Store},
    ports::Policy,
    readiness::Readiness,
    resources::{self, reserve_mb},
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
pub(crate) struct Start {
    pub project: Option<String>,
    pub config: Option<String>,
    pub directory: Option<PathBuf>,
    pub mode: String,
    pub readiness: Option<Readiness>,
    pub port: Policy,
}

pub(crate) struct Options {
    pub mode: String,
    pub port: Policy,
    pub previous_port: Option<u16>,
}

struct Entry {
    engine: Arc<Engine>,
    readiness: Option<Readiness>,
    port: Policy,
    claim_mb: u64,
}

#[derive(Default)]
struct Registry {
    entries: Vec<Entry>,
    closing: bool,
    last_id: u64,
}

impl Entry {
    fn restart_options(&self, request: &mut Start) -> (Option<Arc<Engine>>, Option<u16>) {
        let state = self.engine.status();
        request.project = request.project.take().or(state.project.clone());
        let mut port = None;
        if request.project == state.project {
            request.config = request.config.take().or(state.config.clone());
            request.directory = request.directory.take().or(state.directory.clone());
            if request.config == state.config {
                if request.readiness.is_none() {
                    request.readiness = self.readiness.clone();
                }
                if request.port == Policy::Default {
                    request.port = self.port;
                    port = state.port;
                }
            }
        }
        (state.busy().then(|| self.engine.clone()), port)
    }
}

impl Registry {
    fn select(&self, id: Option<&str>) -> Result<Option<&Entry>, Value> {
        if let Some(id) = id {
            for (index, entry) in self.entries.iter().enumerate() {
                let state = entry.engine.state.lock().unwrap();
                if state.operation_id.as_deref() != Some(id) {
                    continue;
                }
                // Keep the old operation observable while it drains. Once the
                // replacement takes over, wait can read the terminal result on disk.
                if !state.busy()
                    && self.entries[index + 1..]
                        .iter()
                        .any(|newer| newer.engine.state.lock().unwrap().directory == state.directory)
                {
                    break;
                }
                return Ok(Some(entry));
            }
            return Err(json!({"ok":false,"code":"operation_replaced",
                "error":"El ID no corresponde a una ejecución actual"}));
        }
        let mut active = self.entries.iter().filter(|e| e.engine.busy());
        let first = active.next();
        if active.next().is_some() {
            return Err(json!({"ok":false,"code":"operation_required",
                "error":"Hay varias ejecuciones. Consultá status y usá --operation ID"}));
        }
        Ok(first.or_else(|| self.entries.last()))
    }

    fn admit(&self, claim_mb: u64, reserve_mb: u64, host: &resources::HostResources) -> Result<(), Value> {
        let mut active = false;
        let mut pending = 0u64;
        for entry in &self.entries {
            let state = entry.engine.state.lock().unwrap();
            if !state.busy() {
                continue;
            }
            active = true;
            let used = if state.state == "running" {
                entry.engine.ram_bytes()
            } else {
                0
            };
            if used == 0 || state.readiness == "pending" {
                pending = pending.saturating_add(resources::pending_claim_mb(entry.claim_mb, used));
            }
        }
        // Like the job scheduler, allow the first run to make progress. Once
        // ready, its working set is already accounted for in available RAM.
        if active
            && host.total_ram_mb > 0
            && host
                .free_ram_mb
                .saturating_sub(reserve_mb)
                .saturating_sub(pending)
                < claim_mb
        {
            return Err(json!({"ok":false,"code":"insufficient_memory",
                "error":"No hay RAM libre suficiente para otra ejecución. Reintentá cuando se libere memoria",
                "free_ram_mb":host.free_ram_mb,"reserve_ram_mb":reserve_mb,"pending_ram_mb":pending,"requested_ram_mb":claim_mb}));
        }
        Ok(())
    }

    fn occupied(&self, directory: &Path, except: Option<&Arc<Engine>>) -> bool {
        self.entries.iter().any(|entry| {
            if except.is_some_and(|old| Arc::ptr_eq(old, &entry.engine)) {
                return false;
            }
            let state = entry.engine.state.lock().unwrap();
            state.busy() && state.directory.as_deref() == Some(directory)
        })
    }
}

// One registry per owner. A slot covers an entire launch, including the gap
// between accepting a restart and releasing the previous Java process tree.
pub(crate) struct Applications {
    pub store: Store,
    pub logs: Arc<Mutex<LogBook>>,
    registry: Mutex<Registry>,
    builds: Arc<Mutex<()>>,
    reserve_mb: u64,
}

impl Applications {
    pub(crate) fn new(store: Store) -> Arc<Self> {
        // Clean abandoned snapshots once, never when adding another application.
        if let Ok(entries) = fs::read_dir(store.home.join("runs")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.is_empty() && name.bytes().all(|c| c.is_ascii_digit() || c == b'-') {
                    let _ = fs::remove_file(entry.path().join("application.jar"));
                    let _ = fs::remove_dir(entry.path());
                }
            }
        }
        Arc::new(Self {
            reserve_mb: store
                .load()
                .ok()
                .and_then(|s| s.job_ram_reserve_mb)
                .unwrap_or(resources::DEFAULT_RAM_RESERVE_MB),
            logs: Arc::new(Mutex::new(LogBook::new(store.home.join("logs")))),
            store,
            registry: Mutex::new(Registry::default()),
            builds: Arc::new(Mutex::new(())),
        })
    }

    pub(crate) fn note(&self, message: impl AsRef<str>) {
        self.logs
            .lock()
            .unwrap()
            .append_for(0, format!("\n[Soma] {}\n", message.as_ref()));
    }

    pub(crate) fn busy(&self) -> bool {
        self.registry
            .lock()
            .unwrap()
            .entries
            .iter()
            .any(|e| e.engine.busy())
    }

    pub(crate) fn flush_results(&self) -> std::io::Result<()> {
        for entry in &self.registry.lock().unwrap().entries {
            entry.engine.flush_result()?;
        }
        Ok(())
    }

    pub(crate) fn shutdown(&self) {
        let mut registry = self.registry.lock().unwrap();
        registry.closing = true;
        for entry in &registry.entries {
            entry.engine.stop();
        }
    }

    pub(crate) fn stop(&self, id: Option<&str>) -> Value {
        let registry = self.registry.lock().unwrap();
        match registry.select(id) {
            Ok(Some(entry)) => entry.engine.stop(),
            Ok(None) => json!({"ok":true,"state":"idle"}),
            Err(error) => error,
        }
    }

    pub(crate) fn statuses(&self) -> Vec<(u64, Status)> {
        self.registry
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|e| (e.engine.log_key, e.engine.status()))
            .collect()
    }

    // An incomplete sample is unknown, never a reassuring partial total.
    pub(crate) fn total_bytes<'a>(states: impl Iterator<Item = &'a Status>) -> Option<u64> {
        states
            .filter(|s| s.busy())
            .map(|s| s.private_working_set_bytes)
            .sum()
    }

    pub(crate) fn observe_status(&self, request: &Value) -> Value {
        let id = request["operation"].as_str();
        let registry = self.registry.lock().unwrap();
        if id.is_some() || request["check_health"] == true {
            match registry.select(id) {
                Err(error) => return error,
                Ok(Some(entry)) => {
                    let engine = entry.engine.clone();
                    drop(registry);
                    return engine.observe_status(request);
                }
                Ok(None) => {}
            }
        }
        let operations = registry
            .entries
            .iter()
            .map(|e| e.engine.status())
            .filter(Status::busy)
            .collect::<Vec<_>>();
        let state = match operations.len() {
            0 => registry
                .entries
                .last()
                .map(|e| e.engine.status())
                .unwrap_or_default(),
            1 => operations[0].clone(),
            _ => Status {
                state: "multiple".into(),
                ..Default::default()
            },
        };
        let host = resources::host_resources();
        json!({"ok":true,"status":state,"operations":operations,"active_count":operations.len(),
            "total_private_working_set_bytes":Self::total_bytes(operations.iter()),
            "owner":{"state":"reachable"},"execution_state":state.state,
            "observed_at_ms":crate::observation::timestamp(),"historical":false,
            "health":{"state":if request["check_health"] == true {"not_running"} else {"not_checked"},"checked_now":false},
            "log_directory":self.store.home.join("logs"),"config_file":self.store.path(),
            "free_ram_mb":host.free_ram_mb, "reserve_ram_mb":reserve_mb(&host, self.reserve_mb)})
    }

    pub(crate) fn observe_logs(&self, request: &Value) -> Value {
        let registry = self.registry.lock().unwrap();
        let entry = registry.select(request["operation"].as_str()).ok().flatten();
        let status = entry.map(|e| e.engine.status()).unwrap_or_default();
        self.logs.lock().unwrap().observe(request, &status)
    }

    pub(crate) fn start(&self, mut request: Start, expected: Option<&str>) -> Value {
        let mut registry = self.registry.lock().unwrap();
        if registry.closing {
            return json!({"ok":false,"code":"owner_closing","error":"Soma se está cerrando"});
        }
        let (previous, previous_port) = if request.mode == "restart" {
            request.mode = "run".into();
            match registry.select(expected) {
                Ok(Some(entry)) => entry.restart_options(&mut request),
                Ok(None) => (None, None),
                Err(error) => return error,
            }
        } else {
            (None, None)
        };
        if !matches!(request.mode.as_str(), "run" | "build" | "reuse") {
            return crate::error("Modo inválido");
        }
        let (p, mut c) = match self.store.target(
            request.project.as_deref().unwrap_or(""),
            request.config.as_deref(),
            request.directory.as_deref(),
        ) {
            Ok(target) => target,
            Err(error) => return crate::error(error),
        };
        if let Some(old) = &previous {
            let state = old.status();
            if state.project.as_ref() != Some(&p.id) || state.directory.as_ref() != Some(&p.directory) {
                return crate::error(
                    "Restart requiere el mismo proyecto y worktree. Usá run para otro checkout",
                );
            }
        }
        if registry.occupied(&p.directory, previous.as_ref()) {
            return json!({"ok":false,"code":"busy","error":"Ya hay una ejecución activa en este checkout"});
        }
        if let Some(spec) = &request.readiness {
            if let Err(error) = spec.target() {
                return crate::error(error);
            }
            c.readiness = Some(spec.clone());
        }
        let claim_mb = startup_mb(&c);
        if previous.is_none() {
            let host = resources::host_resources();
            if let Err(error) = registry.admit(claim_mb, reserve_mb(&host, self.reserve_mb), &host) {
                return error;
            }
        }
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        registry.last_id = (timestamp.as_nanos() as u64).max(registry.last_id + 1);
        let id = format!("{}-{}", registry.last_id, std::process::id());
        let state = Status {
            state: "checking".into(),
            operation_id: Some(id.clone()),
            project: Some(p.id.clone()),
            config: Some(c.id.clone()),
            started_at: Some(timestamp.as_secs()),
            directory: Some(p.directory.clone()),
            phase: if previous.is_some() {
                "reiniciando".into()
            } else {
                String::new()
            },
            ..Default::default()
        };
        let engine = match Engine::application(self.store.clone(), self.logs.clone(), state) {
            Ok(engine) => engine,
            Err(error) => return crate::error(error),
        };
        registry
            .entries
            .retain(|e| e.engine.busy() || e.engine.flush_result().is_err());
        registry.entries.push(Entry {
            engine: engine.clone(),
            readiness: request.readiness,
            port: request.port,
            claim_mb,
        });
        let state = if let Some(old) = &previous {
            old.stop();
            "restarting"
        } else {
            "checking"
        };
        engine.launch(
            p,
            c,
            Options {
                mode: request.mode,
                port: request.port,
                previous_port,
            },
            self.builds.clone(),
            previous,
        );
        json!({"ok":true,"operation_id":id,"state":state})
    }

    pub(crate) fn switch_branch(&self, project: &str, directory: Option<&Path>, branch: &str) -> Value {
        let registry = self.registry.lock().unwrap();
        let (p, _) = match self.store.target(project, None, directory) {
            Ok(target) => target,
            Err(e) => return crate::error(e),
        };
        if registry.occupied(&p.directory, None) {
            return json!({"ok":false,"code":"busy","error":"Detené la ejecución de este checkout antes de cambiar de rama"});
        }
        let switch = || {
            let _runtime = crate::git::CheckoutLease::runtime(&p.directory)?;
            let _lease = crate::git::CheckoutLease::acquire(&p.directory)?;
            crate::git::switch(&p.directory, branch)?;
            Ok::<_, String>(json!({"ok":true,"directory":p.directory,
                "branch":crate::model::branch(&p.directory),"head":crate::git::head(&p.directory)}))
        };
        switch().unwrap_or_else(crate::error)
    }
}

fn startup_mb(config: &Config) -> u64 {
    if let RunSpec::JavaJar { jvm_args, .. } = &config.run {
        if let Some(size) = jvm_args.iter().rev().find_map(|arg| {
            arg.strip_prefix("-Xmx")
                .or_else(|| arg.strip_prefix("-XX:MaxHeapSize="))
        }) {
            let digits = size.trim_end_matches(['k', 'K', 'm', 'M', 'g', 'G', 't', 'T']);
            if let Ok(value) = digits.parse::<u64>() {
                let mb = match &size[digits.len()..] {
                    "g" | "G" => value.saturating_mul(1024),
                    "m" | "M" => value,
                    "k" | "K" => value.div_ceil(1024),
                    "t" | "T" => value.saturating_mul(1024 * 1024),
                    _ => value.div_ceil(1024 * 1024),
                };
                return mb.max(1);
            }
        }
    }
    resources::MIN_RAM_PER_FORK_MB
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_protects_the_host_and_charges_only_pending_launches() {
        let config: Config = serde_json::from_value(json!({
            "id":"compact", "name":"Compact",
            "run":{"kind":"java_jar","artifact":"server.jar","jvm_args":["-Xmx1g","-Xmx640m"]}
        }))
        .unwrap();
        let claim = startup_mb(&config);
        assert_eq!(claim, 640);
        let mut host = resources::HostResources {
            total_ram_mb: 16384,
            free_ram_mb: 3584,
            logical_cores: 8,
        };
        let mut registry = Registry::default();
        // The first application retains the single-application behavior even
        // if the user's reserve consumes all currently available memory.
        assert!(registry.admit(claim, 3584, &host).is_ok());
        let home = std::env::temp_dir().join(format!("soma-admission-{}", std::process::id()));
        fs::create_dir(&home).unwrap();
        let logs = Arc::new(Mutex::new(LogBook::new(home.clone())));
        let state = Status {
            state: "building".into(),
            operation_id: Some("1".into()),
            ..Default::default()
        };
        let engine = Engine::application(Store { home: home.clone() }, logs, state).unwrap();
        registry.entries.push(Entry {
            engine: engine.clone(),
            readiness: None,
            port: Policy::Default,
            claim_mb: claim,
        });
        host.free_ram_mb += 1279;
        let error = registry.admit(claim, 3584, &host).unwrap_err();
        assert_eq!(error["code"], "insufficient_memory");
        assert_eq!(error["pending_ram_mb"], 640);
        host.free_ram_mb += 1;
        assert!(registry.admit(claim, 3584, &host).is_ok());
        engine.state.lock().unwrap().state = "stopped".into();
        host.free_ram_mb = 3584;
        assert!(registry.admit(claim, 3584, &host).is_ok());
        fs::remove_dir_all(home).unwrap();
    }
}
