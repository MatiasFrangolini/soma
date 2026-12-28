use crate::{
    engine::Engine,
    model::{self, CommandSpec, Project, Result, Store},
    reports::{self, Evidence},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) const HISTORY: usize = 100;
pub(crate) const PENDING: usize = 128;
pub(crate) const JSON_LIMIT: usize = 256 * 1024;
const LOG_BUDGET: u64 = 30 * 1024 * 1024;
const ACTIVE_LOG_BUDGET: u64 = 3 * 1024 * 1024;
const PARTICIPANTS: usize = 128;
const ALIASES: usize = 128;
fn utc_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn ms(instant: Instant) -> u64 {
    instant.elapsed().as_millis().min(u64::MAX as u128) as u64
}
fn identity(prefix: &str) -> String {
    unsafe {
        let mut guid = std::mem::zeroed();
        if windows_sys::Win32::System::Com::CoCreateGuid(&mut guid) == 0 {
            return format!(
                "{prefix}-{:08x}{:04x}{:04x}{}",
                guid.data1,
                guid.data2,
                guid.data3,
                guid.data4
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            );
        }
    }
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "{prefix}-{}-{}-{}",
        utc_ms(),
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    use std::io::Read;
    let file = fs::File::open(path).map_err(|_| "Archivo de trabajo no encontrado")?;
    let mut bytes = Vec::new();
    file.take(JSON_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > JSON_LIMIT {
        return Err("Archivo de trabajo demasiado grande".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "Archivo de trabajo inválido".into())
}
pub(crate) fn valid_id(id: &str) -> bool {
    id.starts_with("job-")
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn terminal(state: &str) -> bool {
    matches!(
        state,
        "completed" | "failed" | "cancelled" | "interrupted" | "invalidated" | "joined"
    )
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Timings {
    pub preparation_ms: Option<u64>,
    pub worker_wait_ms: Option<u64>,
    pub checkout_wait_ms: Option<u64>,
    pub checkout_retry_wait_ms: Option<u64>,
    pub verification_ms: Option<u64>,
    pub soma_queue_ms: Option<u64>,
    pub resource_wait_ms: Option<u64>,
    pub adapter_and_maven_ms: Option<u64>,
    pub maven_ms: Option<u64>,
    pub evidence_ms: Option<u64>,
    pub total_ms: Option<u64>,
    pub preparation: Option<PlanTimings>,
    pub pre_execution: Option<PlanTimings>,
    pub final_verification: Option<PlanTimings>,
    pub report_collection_ms: Option<u64>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct PlanTimings {
    pub reactor_ms: u64,
    pub configuration_ms: u64,
    pub environment_ms: u64,
    pub adapter_ms: u64,
    pub fingerprint: model::FingerprintTimings,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub job_id: String,
    pub canonical_job_id: Option<String>,
    pub state: String,
    pub kind: String,
    pub project: String,
    pub config: String,
    pub directory: PathBuf,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub fingerprint: Option<String>,
    pub adapter_digest: Option<String>,
    pub requested_maven_args: Vec<String>,
    #[serde(default)]
    pub effective_maven_args: Option<Vec<String>>,
    pub created_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub exit_code: Option<u32>,
    pub forced: bool,
    pub error: Option<String>,
    pub timings: Timings,
    #[serde(default)]
    pub resource_usage: Option<crate::resources::TreeUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_budget: Option<crate::resources::ResourceBudget>,
    pub evidence: Evidence,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub directory: PathBuf,
    pub config: String,
    pub kind: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub serial: bool,
}
#[derive(Clone)]
struct Plan {
    branch: String,
    head: Option<String>,
    project: Project,
    input_roots: Vec<PathBuf>,
    modules: Vec<PathBuf>,
    environment: BTreeMap<String, String>,
    wrapper: String,
    daemon: bool,
    args: Vec<String>,
    adapter: Option<CommandSpec>,
    adapter_digest: String,
    parallel_safe: Option<bool>,
    max_forks: Option<u32>,
    ram_reserve_mb: u64,
    serial: bool,
    key: String,
    observed: PlanTimings,
}
#[derive(Serialize, Deserialize)]
pub struct MavenRequest {
    pub executable: String,
    pub directory: PathBuf,
    pub args: Vec<String>,
    pub soma_cli: PathBuf,
    pub data_directory: PathBuf,
    pub job_id: String,
    pub event_token: String,
    pub kind: String,
    pub budget: crate::resources::ResourceBudget,
}
struct Entry {
    signals: Option<crate::job_signal::Signals>,
    record: Record,
    request: Option<Request>,
    plan: Option<Plan>,
    participants: BTreeSet<String>,
    cancel: Arc<AtomicBool>,
    accepted: Instant,
    checkout_elapsed: Duration,
    blocked_since: Option<Instant>,
    external_since: Option<Instant>,
    retry_at: Option<Instant>,
    prepared: Option<Instant>,
    admission_started: Option<Instant>,
    maven_started: Option<Instant>,
    event_token: String,
    runner: Option<Arc<Engine>>,
}
impl Entry {
    fn notify(&mut self) {
        if let Some(signals) = &self.signals {
            if self.record.state != "preparing" { signals.prepared.set(); }
            if terminal(&self.record.state) {
                signals.finished.set();
                self.signals = None;
            }
        }
    }
}
struct State {
    cpu: crate::resources::CpuLoad,
    entries: BTreeMap<String, Entry>,
    preparing: VecDeque<String>,
    ready: VecDeque<String>,
    active_checkouts: BTreeSet<PathBuf>,
    active_allocated_cores: BTreeMap<String, u32>,
    active_allocated_ram_mb: BTreeMap<String, u64>,
    closing: bool,
    history_error: Option<String>,
    archive: Option<crate::job_history::Archive>,
}
fn worker_count(limit: Option<usize>) -> usize {
    let cores = crate::resources::host_resources().logical_cores as usize;
    limit.unwrap_or(cores).min(cores).min(PENDING)
}

impl State {
    fn account_checkout_wait(&mut self) {
        let now = Instant::now();
        let mut claimed = self.active_checkouts.clone();
        for id in &self.ready {
            let Some(entry) = self.entries.get_mut(id) else { continue };
            let first_free = claimed.insert(entry.record.directory.clone());
            if !first_free && entry.external_since.is_none() {
                entry.blocked_since.get_or_insert(now);
            } else if let Some(start) = entry.blocked_since.take() {
                entry.checkout_elapsed += now.duration_since(start);
            }
        }
    }
}
pub struct Jobs {
    inventory: crate::inventory::Inventory,
    store: Store,
    state: Mutex<State>,
    changed: Condvar,
    preparing: AtomicBool,
    active_test_jobs: Arc<AtomicUsize>,
    concurrency: usize,
    daemons: Arc<crate::daemons::Pool>,
}
pub(crate) fn split_property(args: &[String]) -> Option<Value> {
    args.windows(2).find(|pair| {
        pair[0].strip_prefix("-D").is_some_and(|key| !key.is_empty() && !key.contains('='))
            && pair[1].strip_prefix('.').and_then(|s| s.split_once('=')).is_some_and(|(key, _)|
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)))
    }).map(|_| json!({"ok":false,"code":"split_maven_property","error":"Una propiedad -D llegó en dos argumentos. Pasá la propiedad completa como un elemento del array Maven."}))
}
fn safe_args(args: &[String]) -> Vec<String> {
    let mut property = false;
    let mut secret = false;
    args.iter()
        .map(|a| {
            if secret {
                secret = false;
                return "<redacted>".into();
            }
            if property {
                property = false;
                let key = a.split_once('=').map(|(k, _)| k).unwrap_or(a);
                if matches!(key, "test" | "it.test") { return a.clone(); }
                return format!("{key}=<redacted>");
            }
            if matches!(a.as_str(), "-D" | "--define") {
                property = true;
            }
            if matches!(
                a.as_str(),
                "--encrypt-password" | "--encrypt-master-password" | "-ep" | "-emp"
            ) {
                secret = true;
            }
            if a.starts_with("-D") {
                if let Some((key, value)) = a.split_once('=') {
                    if matches!(key, "-Dtest" | "-Dit.test") {
                        return format!("{key}={value}");
                    }
                    return format!("{key}=<redacted>");
                }
            }
            if let Some(raw) = a.strip_prefix("--define=") {
                let (key, _) = raw.split_once('=').unwrap_or((raw, ""));
                if matches!(key, "test" | "it.test") {
                    return a.clone();
                }
                return format!("--define={key}=<redacted>");
            }
            for prefix in [
                "--encrypt-password=",
                "--encrypt-master-password=",
                "-emp",
                "-ep",
            ] {
                if a.starts_with(prefix) && a.len() > prefix.len() {
                    return format!("{prefix}<redacted>");
                }
            }
            a.clone()
        })
        .collect()
}
fn adapter_digest(adapter: &Option<CommandSpec>) -> Result<String> {
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(adapter).map_err(|e| e.to_string())?);
    if let Some(adapter) = adapter {
        for token in std::iter::once(&adapter.executable).chain(adapter.args.iter()) {
            let path = Path::new(token);
            if path.is_file() {
                digest.update(model::hash_file(path)?);
            }
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}
fn validate_reactor(directory: &Path) -> Result<Vec<PathBuf>> {
    // Every declared reactor module must share the checkout protected by the lease.
    use quick_xml::{events::Event, Reader};
    use std::io::{BufReader, Read};
    let mut pending = vec![directory.join("pom.xml")];
    let mut seen = BTreeSet::new();
    while let Some(pom) = pending.pop() {
        let pom = fs::canonicalize(pom).map_err(|_| "POM del reactor no encontrado")?;
        if !model::plain(pom.clone()).starts_with(directory) {
            return Err("Módulos Maven fuera del checkout no admitidos".into());
        }
        if !seen.insert(pom.clone()) {
            continue;
        }
        if seen.len() > 512 {
            return Err("El reactor excede el límite de 512 módulos".into());
        }
        let file = fs::File::open(&pom).map_err(|e| e.to_string())?;
        if file.metadata().map_err(|e| e.to_string())?.len() > 2 * 1024 * 1024 {
            return Err("POM demasiado grande".into());
        }
        let mut reader = Reader::from_reader(BufReader::new(file.take(2 * 1024 * 1024 + 1)));
        let mut buffer = Vec::new();
        let mut module = None::<String>;
        loop {
            match reader
                .read_event_into(&mut buffer)
                .map_err(|_| "POM XML inválido")?
            {
                Event::Start(e) if e.name().as_ref() == "module" => module = Some(String::new()),
                Event::Text(e) if module.is_some() => module.as_mut().unwrap().push_str(e.as_ref()),
                Event::End(e) if e.name().as_ref() == "module" => {
                    let name = module.take().unwrap_or_default();
                    let name = quick_xml::escape::unescape(name.trim())
                        .map_err(|_| "Módulo XML inválido")?;
                    if name.contains("${") {
                        return Err("Módulos con rutas calculadas requieren una configuración explícita futura".into());
                    }
                    let target = pom.parent().unwrap().join(name.as_ref());
                    pending.push(if target.is_dir() {
                        target.join("pom.xml")
                    } else {
                        target
                    });
                }
                Event::DocType(_) => return Err("El POM no admite DTD".into()),
                Event::Eof => break,
                _ => {}
            }
            buffer.clear();
        }
    }
    Ok(seen
        .into_iter()
        .map(|pom| model::plain(pom.parent().unwrap().to_path_buf()))
        .collect())
}
fn plan(store: &Store, request: &Request, inventory: &crate::inventory::Inventory, previous_roots: &[PathBuf]) -> Result<Plan> {
    let mut observed = PlanTimings::default();
    if !matches!(request.kind.as_str(), "test" | "build") {
        return Err("kind debe ser test o build".into());
    }
    if request.args.len() > 256
        || request.args.iter().any(|a| a.len() > 4096)
        || request.args.iter().map(String::len).sum::<usize>() > 48 * 1024
    {
        return Err("Demasiados argumentos Maven".into());
    }
    if request
        .args
        .iter()
        .any(|a| a.starts_with("-Dsurefire.reportNameSuffix"))
    {
        return Err(
            "Soma reserva surefire.reportNameSuffix para identificar la evidencia del trabajo"
                .into(),
        );
    }
    let directory =
        model::plain(fs::canonicalize(&request.directory).map_err(|_| "El checkout no existe")?);
    if request.args.iter().any(|a| {
        a == "-f"
            || a.starts_with("-f=")
            || a.starts_with("--file")
            || (a.starts_with("-f") && a.len() > 2)
    }) {
        return Err(
            "Esta entrega ejecuta el pom.xml del checkout elegido; no admite -f/--file".into(),
        );
    }
    let clock = Instant::now();
    let modules = validate_reactor(&directory)?;
    observed.reactor_ms = ms(clock);
    let clock = Instant::now();
    let (settings, project, test) = store.test_target(&directory, &request.config)?;
    let config = test.context();
    observed.configuration_ms = ms(clock);
    if !project.directory.join("pom.xml").is_file() {
        return Err("El checkout no contiene pom.xml".into());
    }
    let clock = Instant::now();
    let mut environment = model::environment(&project, &config)?;
    model::ensure_fast_maven_opts(&mut environment);
    observed.environment_ms = ms(clock);
    let mvnd = if settings.maven_daemon == Some(true) { model::find_executable("mvnd", &environment) } else { None };
    let daemon = mvnd.is_some();
    let wrapper = match mvnd {
        Some(path) => path.to_string_lossy().into_owned(),
        None if project.directory.join("mvnw.cmd").is_file() => project.directory.join("mvnw.cmd").to_string_lossy().into(),
        None => "mvn.cmd".into(),
    };
    let args = if request.args.is_empty() {
        vec![if request.kind == "test" {
            "test"
        } else {
            "package"
        }
        .into()]
    } else {
        request.args.clone()
    };
    let clock = Instant::now();
    let adapter_digest = adapter_digest(&settings.job_adapter)?;
    let wrapper_digest = if Path::new(&wrapper).is_file() { Some(model::hash_file(Path::new(&wrapper))?) } else { None };
    observed.adapter_ms = ms(clock);
    let mut digest = Sha256::new();
    let input_roots = model::input_roots(&project, &config);
    let (fingerprint, timings, branch, head) = model::fingerprint_observed(&project, &config, &environment, Some(inventory), &input_roots, previous_roots)?;
    observed.fingerprint = timings;
    digest.update(fingerprint);
    digest.update(&request.kind);
    digest.update(if request.serial { b"serial:1" } else { b"serial:0" });
    digest.update(serde_json::to_vec(&args).map_err(|e| e.to_string())?);
    digest.update(&adapter_digest);
    if let Some(digest_value) = wrapper_digest {
        digest.update(digest_value);
    }
    Ok(Plan {
        branch, head,
        input_roots,
        project,
        modules,
        environment,
        wrapper,
        daemon,
        args,
        adapter: settings.job_adapter,
        adapter_digest,
        parallel_safe: test.parallel_safe,
        max_forks: test.max_forks,
        ram_reserve_mb: settings
            .job_ram_reserve_mb
            .unwrap_or(crate::resources::DEFAULT_RAM_RESERVE_MB),
        serial: request.serial,
        key: format!("{:x}", digest.finalize()),
        observed,
    })
}
impl Jobs {
    pub fn new(store: Store) -> Result<Arc<Self>> {
        let concurrency = worker_count(store.load()?.job_concurrency);
        fs::create_dir_all(store.home.join("jobs")).map_err(|e| e.to_string())?;
        let archive = crate::job_history::Archive::open(&store);
        let mut recovered = Vec::new();
        let mut residues = Vec::new();
        let mut state = State {
            entries: BTreeMap::new(),
            preparing: VecDeque::new(),
            ready: VecDeque::new(),
            active_checkouts: BTreeSet::new(),
            cpu: Default::default(),
            active_allocated_cores: BTreeMap::new(),
            active_allocated_ram_mb: BTreeMap::new(),
            closing: false,
            history_error: archive.as_ref().err().cloned(),
            archive: archive.ok(),
        };
        for directory in fs::read_dir(store.home.join("jobs"))
            .map_err(|e| e.to_string())?
            .flatten()
        {
            let id = directory.file_name().to_string_lossy().into_owned();
            if !valid_id(&id) {
                continue;
            }
            if state.entries.len() >= 1000 { break; }
            let Ok(mut record) = read_json::<Record>(&directory.path().join("result.json")) else {
                if residues.len() < 1000 { residues.push(directory.path()); }
                continue;
            };
            if record.job_id != id {
                continue;
            }
            if !terminal(&record.state) {
                recovered.push(id.clone());
                record.state = "interrupted".into();
                record.finished_at_ms = Some(utc_ms());
                record.error =
                    Some("El dueño anterior terminó antes de registrar el resultado".into());
            }
            let _ = fs::remove_file(directory.path().join("request.json"));
            state.entries.insert(
                id,
                Entry {
                    signals: None,
                    record,
                    request: None,
                    plan: None,
                    participants: BTreeSet::new(),
                    cancel: Arc::new(AtomicBool::new(false)),
                    accepted: Instant::now(),
                    checkout_elapsed: Duration::ZERO,
                    blocked_since: None,
                    external_since: None,
                    retry_at: None,
                    prepared: None,
                    admission_started: None,
                    maven_started: None,
                    event_token: String::new(),
                    runner: None,
                },
            );
        }
        let jobs = Arc::new(Self {
            daemons: Arc::new(crate::daemons::Pool::new(&store.home)),
            inventory: Default::default(),
            store,
            state: Mutex::new(state),
            changed: Condvar::new(),
            preparing: AtomicBool::new(false),
            active_test_jobs: Arc::new(AtomicUsize::new(0)),
            concurrency,
        });
        {
            let mut state = jobs.state.lock().unwrap();
            for id in recovered {
                jobs.persist(&state.entries[&id].record)?;
            }
            jobs.prune(&mut state, LOG_BUDGET);
        }
        if !residues.is_empty() {
            let own = jobs.clone();
            std::thread::spawn(move || {
                for batch in residues.chunks(8) {
                    let state = own.state.lock().unwrap();
                    let state = own.changed.wait_while(state, |s| !s.closing &&
                        (!s.active_checkouts.is_empty() || s.entries.values().any(|e| !terminal(&e.record.state)))).unwrap();
                    if state.closing { return; }
                    drop(state);
                    for path in batch { reconcile_empty_job(path); }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
        }
        let own = jobs.clone();
        std::thread::spawn(move || own.prepare_loop());
        for _ in 0..concurrency {
            let own = jobs.clone();
            std::thread::spawn(move || own.execute_loop());
        }
        Ok(jobs)
    }
    fn directory(&self, id: &str) -> PathBuf {
        self.store.home.join("jobs").join(id)
    }
    fn persist(&self, record: &Record) -> Result<()> {
        let directory = self.directory(&record.job_id);
        fs::create_dir_all(directory.join("logs")).map_err(|e| e.to_string())?;
        let temp = directory.join("result.json.tmp");
        fs::write(
            &temp,
            serde_json::to_vec(record).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        fs::rename(temp, directory.join("result.json")).map_err(|e| e.to_string())
    }
    fn update(&self, state: &mut State, id: &str, action: impl FnOnce(&mut Entry)) {
        if let Some(entry) = state.entries.get_mut(id) {
            action(entry);
            if let Err(error) = self.persist(&entry.record) {
                entry.record.error = Some(format!("No se pudo guardar el resultado: {error}"));
                if terminal(&entry.record.state) && entry.record.state != "joined" {
                    entry.record.state = "failed".into();
                }
            }
            entry.notify();
        }
    }
    fn finish(&self, id: &str, state_name: &str, error: Option<String>) {
        let mut state = self.state.lock().unwrap();
        self.update(&mut state, id, |entry| {
            entry.record.state = state_name.into();
            entry.record.error = error;
            entry.record.finished_at_ms = Some(utc_ms());
            entry.record.timings.total_ms = Some(ms(entry.accepted));
            entry.plan = None;
            entry.request = None;
            entry.runner = None;
            entry.participants.clear();
        });
        let _ = fs::remove_file(self.directory(id).join("request.json"));
        self.prune(&mut state, LOG_BUDGET);
        self.changed.notify_all();
    }
    pub fn submit(&self, request: Request) -> Value {
        if let Some(error) = split_property(&request.args) { return error; }
        let mut state = self.state.lock().unwrap();
        if state.closing {
            return crate::error("Soma se está cerrando");
        }
        self.prune(&mut state, LOG_BUDGET);
        if let Some(error) = &state.history_error {
            return json!({"ok":false,"code":"history_unavailable","error":error,"next_action":"repair_history_storage"});
        }
        if state.entries.values().filter(|e| terminal(&e.record.state) && e.record.canonical_job_id.is_none()).count() > HISTORY
            || state.entries.values().filter(|e| e.record.canonical_job_id.is_some()).count() > ALIASES {
            return crate::error("No se pudo archivar el historial; revisá el almacenamiento antes de enviar otro trabajo");
        }
        if state
            .entries
            .values()
            .filter(|e| !terminal(&e.record.state))
            .count()
            >= PENDING
        {
            return crate::error("La cola alcanzó su límite de 128 trabajos pendientes");
        }
        let id = identity("job");
        let participant = identity("part");
        let record = Record {
            job_id: id.clone(),
            canonical_job_id: None,
            state: "preparing".into(),
            kind: request.kind.clone(),
            project: String::new(),
            config: request.config.clone(),
            directory: request.directory.clone(),
            branch: None,
            head: None,
            fingerprint: None,
            adapter_digest: None,
            requested_maven_args: safe_args(&request.args),
            effective_maven_args: None,
            created_at_ms: utc_ms(),
            finished_at_ms: None,
            exit_code: None,
            forced: false,
            error: None,
            timings: Timings::default(),
            resource_usage: None,
            resource_budget: None,
            evidence: Evidence::default(),
        };
        if let Err(error) = self.persist(&record) {
            return crate::error(error);
        }
        state.entries.insert(
            id.clone(),
            Entry {
                signals: crate::job_signal::Signals::new(&id),
                record,
                request: Some(request),
                plan: None,
                participants: BTreeSet::from([participant.clone()]),
                cancel: Arc::new(AtomicBool::new(false)),
                accepted: Instant::now(),
                checkout_elapsed: Duration::ZERO,
                blocked_since: None,
                external_since: None,
                retry_at: None,
                prepared: None,
                admission_started: None,
                maven_started: None,
                event_token: identity("event"),
                runner: None,
            },
        );
        state.preparing.push_back(id.clone());
        self.changed.notify_all();
        json!({"ok":true,"job_id":id,"participant_id":participant,"state":"preparing"})
    }
    fn resolve(state: &State, id: &str) -> Option<String> {
        let entry = state.entries.get(id)?;
        Some(
            entry
                .record
                .canonical_job_id
                .clone()
                .unwrap_or_else(|| id.into()),
        )
    }
    pub fn status(&self, id: &str) -> Value {
        self.observe(id, None)
    }
    pub fn observe(&self, id: &str, until: Option<&str>) -> Value {
        let state = self.state.lock().unwrap();
        let Some(canonical) = Self::resolve(&state, id) else {
            drop(state);
            return Self::offline(&self.store, id, None);
        };
        let Some(entry) = state.entries.get(&canonical) else {
            drop(state);
            return Self::offline(&self.store, id, None);
        };
        if (until == Some("finished") && !terminal(&entry.record.state))
            || (until == Some("prepared") && entry.record.state == "preparing") {
            return json!({"ok":true,"pending":true,"job_id":canonical,"signal":entry.signals.is_some()});
        }
        let wait_reason = match entry.record.state.as_str() {
            "queued" if state.active_checkouts.contains(&entry.record.directory) => Some("checkout_in_use"),
            "queued" => Some("soma_queue"),
            "waiting_checkout" => Some("checkout_in_use"),
            "waiting_resources" => Some("resource_admission"),
            _ => None,
        };
        json!({"ok":true,"job_id":canonical,"requested_job_id":id,"job":entry.record,"wait_reason":wait_reason,
            "history_error":state.history_error,"participants":entry.participants.len(),"worker_pid":entry.runner.as_ref().and_then(|r|r.status().worker_pid)})
    }
    pub fn list(&self, request: &Value) -> Value {
        let summary = request["summary"] == true;
        let state = self.state.lock().unwrap();
        let mut selected: Vec<_> = state
            .entries
            .values()
            .filter(|e| e.record.canonical_job_id.is_none())
            .filter(|e| request["path"].as_str().is_none_or(|path| e.record.directory.to_string_lossy().to_lowercase() == path))
            .filter(|e| request["states"].as_str().is_none_or(|states| states.split(',').any(|s| s == e.record.state)))
            .collect();
        selected.sort_by(|a,b| b.record.created_at_ms.cmp(&a.record.created_at_ms).then_with(|| a.record.job_id.cmp(&b.record.job_id)));
        let matched = selected.len();
        if let Some(limit) = request["limit"].as_u64() { selected.truncate(limit.min(usize::MAX as u64) as usize); }
        let records = selected.into_iter()
            .map(|e| {
                if summary {
                    let mut value = crate::job_output::compact(&json!(e.record));
                    value["participants"] = json!(e.participants.len());
                    value["historical"] = json!(terminal(&e.record.state));
                    value
                } else { json!({"job_id":e.record.job_id,"state":e.record.state,"kind":e.record.kind,
                "project":e.record.project,"directory":e.record.directory,"config":e.record.config,
                "created_at_ms":e.record.created_at_ms,"participants":e.participants.len()}) }
            })
            .collect::<Vec<_>>();
        json!({"ok":true,"filtered_matched":matched,"jobs":records,"concurrency":self.concurrency,"retained_limit":HISTORY,"log_budget_bytes":LOG_BUDGET,"history_error":state.history_error})
    }
    pub fn release(&self, id: &str, participant: &str) -> Value {
        let mut state = self.state.lock().unwrap();
        let Some(canonical) = Self::resolve(&state, id) else {
            return crate::error("Trabajo no encontrado");
        };
        let Some(entry) = state.entries.get_mut(&canonical) else {
            return crate::error("Trabajo vencido");
        };
        if !entry.participants.remove(participant) {
            return crate::error(
                "La participación no corresponde a este trabajo o ya fue retirada",
            );
        }
        let remaining = entry.participants.len();
        if remaining == 0 && !terminal(&entry.record.state) {
            entry.cancel.store(true, Ordering::SeqCst);
            if entry.record.state == "preparing" || entry.plan.is_some() {
                entry.record.state = "cancelled".into();
                entry.record.finished_at_ms = Some(utc_ms());
                entry.record.timings.total_ms = Some(ms(entry.accepted));
                entry.plan = None;
                entry.request = None;
            } else {
                entry.record.state = "cancelling".into();
            }
        }
        let _ = self.persist(&entry.record);
        entry.notify();
        self.prune(&mut state, LOG_BUDGET);
        self.changed.notify_all();
        json!({"ok":true,"job_id":canonical,"participants":remaining})
    }
    pub fn cancel(&self, id: &str, force: bool) -> Value {
        let mut state = self.state.lock().unwrap();
        let Some(canonical) = Self::resolve(&state, id) else {
            return crate::error("Trabajo no encontrado");
        };
        let Some(entry) = state.entries.get_mut(&canonical) else {
            return crate::error("Trabajo vencido");
        };
        if terminal(&entry.record.state) {
            return json!({"ok":true,"job_id":canonical,"state":entry.record.state,"already_finished":true});
        }
        let participants = entry.participants.len();
        if participants > 1 && !force {
            return json!({
                "ok": false,
                "code": "multiple_participants",
                "job_id": canonical,
                "participants": participants,
                "error": "El trabajo tiene múltiples participantes activos; usá --force para cancelarlo o jobs release con tu --participant"
            });
        }
        entry.cancel.store(true, Ordering::SeqCst);
        if entry.record.state == "preparing" || entry.plan.is_some() {
            entry.record.state = "cancelled".into();
            entry.record.finished_at_ms = Some(utc_ms());
            entry.record.timings.total_ms = Some(ms(entry.accepted));
            entry.plan = None;
            entry.request = None;
            entry.participants.clear();
        } else {
            entry.record.state = "cancelling".into();
        }
        let current_state = entry.record.state.clone();
        let _ = self.persist(&entry.record);
        entry.notify();
        self.prune(&mut state, LOG_BUDGET);
        self.changed.notify_all();
        json!({"ok":true,"job_id":canonical,"state":current_state,"cancelled":true,"forced":force})
    }
    pub fn shutdown(&self) {
        let mut state = self.state.lock().unwrap();
        state.closing = true;
        let ids = state.entries.iter().filter(|(_, e)| !terminal(&e.record.state)).map(|(id, _)| id.clone()).collect::<Vec<_>>();
        for id in ids {
            self.update(&mut state, &id, |entry| {
                if !terminal(&entry.record.state) {
                    entry.cancel.store(true, Ordering::SeqCst);
                    if entry.record.state == "preparing" || entry.plan.is_some() {
                        entry.record.state = "cancelled".into();
                        entry.record.finished_at_ms = Some(utc_ms());
                        entry.record.timings.total_ms = Some(ms(entry.accepted));
                        entry.plan = None;
                        entry.request = None;
                    } else {
                        entry.record.state = "cancelling".into();
                    }
                }
            });
        }
        self.changed.notify_all();
    }
    /// A temporary owner stays alive while it keeps a warm Maven daemon.
    pub fn has_warm_daemon(&self) -> bool { !self.daemons.is_empty() }
    pub fn busy(&self) -> bool {
        let state = self.state.lock().unwrap();
        self.preparing.load(Ordering::SeqCst) || !state.active_checkouts.is_empty()
            || state.entries.values().any(|entry| !terminal(&entry.record.state))
    }
    fn prepare_loop(self: Arc<Self>) {
        loop {
            let (id, request, cancel) = {
                let mut state = self.state.lock().unwrap();
                while state.preparing.is_empty() && !state.closing {
                    state = self.changed.wait(state).unwrap();
                }
                if state.closing {
                    return;
                }
                let id = state.preparing.pop_front().unwrap();
                let Some(entry) = state.entries.get(&id) else {
                    continue;
                };
                if terminal(&entry.record.state) {
                    continue;
                }
                let Some(request) = entry.request.clone() else {
                    continue;
                };
                self.preparing.store(true, Ordering::SeqCst);
                (id, request, entry.cancel.clone())
            };
            let clock = Instant::now();
            let prepared = plan(&self.store, &request, &self.inventory, &[]);
            if cancel.load(Ordering::SeqCst) {
                self.finish(&id, "cancelled", None);
            } else {
                match prepared {
                    Err(error) => {
                        let state = if error.starts_with("invalidated:") { "invalidated" } else { "failed" };
                        self.finish(&id, state, Some(error));
                    }
                    Ok(plan) => {
                        let mut state = self.state.lock().unwrap();
                        if state.closing || cancel.load(Ordering::SeqCst) {
                            self.update(&mut state, &id, |entry| {
                                entry.record.state = "cancelled".into();
                                entry.record.finished_at_ms = Some(utc_ms());
                                entry.record.timings.total_ms = Some(ms(entry.accepted));
                                entry.request = None;
                            });
                            self.preparing.store(false, Ordering::SeqCst);
                            continue;
                        }
                        let equivalent = state
                            .entries
                            .iter()
                            .find(|(other, entry)| {
                                *other != &id
                                    && !terminal(&entry.record.state)
                                    && !entry.cancel.load(Ordering::SeqCst)
                                    && entry.record.fingerprint.as_deref() == Some(&plan.key)
                            })
                            .map(|(id, _)| id.clone());
                        if let Some(canonical) = equivalent {
                            if state
                                .entries
                                .get(&canonical)
                                .is_some_and(|e| e.participants.len() >= PARTICIPANTS)
                            {
                                drop(state);
                                self.finish(
                                    &id,
                                    "failed",
                                    Some(
                                        "El trabajo alcanzó su límite de 128 participaciones"
                                            .into(),
                                    ),
                                );
                                self.preparing.store(false, Ordering::SeqCst);
                                continue;
                            }
                            let participants = state
                                .entries
                                .get_mut(&id)
                                .map(|e| std::mem::take(&mut e.participants))
                                .unwrap_or_default();
                            if let Some(entry) = state.entries.get_mut(&canonical) {
                                entry.participants.extend(participants);
                            }
                            self.update(&mut state, &id, |entry| {
                                entry.record.canonical_job_id = Some(canonical);
                                entry.record.state = "joined".into();
                                entry.record.finished_at_ms = Some(utc_ms());
                                entry.record.timings.preparation_ms = Some(ms(clock));
                                entry.record.timings.preparation = Some(plan.observed.clone());
                                entry.request = None;
                            });
                        } else {
                            self.update(&mut state, &id, |entry| {
                                entry.record.state = "queued".into();
                                entry.record.project = plan.project.id.clone();
                                entry.record.directory = plan.project.directory.clone();
                                entry.record.branch = Some(plan.branch.clone());
                                entry.record.head = plan.head.clone();
                                entry.record.fingerprint = Some(plan.key.clone());
                                entry.record.adapter_digest = Some(plan.adapter_digest.clone());
                                entry.record.requested_maven_args = safe_args(&plan.args);
                                entry.record.timings.preparation_ms = Some(ms(clock));
                                entry.record.timings.preparation = Some(plan.observed.clone());
                                entry.prepared = Some(Instant::now());
                                entry.plan = Some(plan);
                            });
                            state.ready.push_back(id.clone());
                        }
                        self.prune(&mut state, LOG_BUDGET);
                        self.changed.notify_all();
                    }
                }
            }
            self.preparing.store(false, Ordering::SeqCst);
        }
    }
    fn allocation(state: &State, plan: &Plan, request: &Request,
        host: &crate::resources::HostResources, idle: u32) -> Option<crate::resources::ResourceBudget> {
        let active_cores = state.active_allocated_cores.values().copied().fold(0u32, u32::saturating_add);
        let active_reserved_ram_mb = state
            .active_allocated_ram_mb
            .iter()
            .map(|(id, &claim)| {
                let runner = state.entries.get(id).and_then(|entry| entry.runner.as_ref());
                crate::resources::pending_claim_mb(claim, runner.map_or(0, |r| r.ram_bytes()))
            })
            .fold(0u64, u64::saturating_add);
        let historical_ram_per_fork_mb = if request.kind == "test" {
            Self::historical_ram_per_fork_mb(state, &plan.project.id)
        } else {
            None
        };

        let explicit_threads = parse_explicit_threads(&plan.args, host.logical_cores);
        let explicit_forks = parse_explicit_forks(&plan.args, host.logical_cores);
        crate::resources::admit(&crate::resources::BudgetInput {
            kind: request.kind.clone(),
            host: host.clone(),
            active_cores,
            active_reserved_ram_mb,
            reserve_ram_mb: plan.ram_reserve_mb,
            historical_ram_per_fork_mb,
            parallel_safe: plan.parallel_safe,
            max_forks: plan.max_forks,
            module_count: parse_selected_module_count(&plan.args, plan.modules.len()),
            explicit_threads,
            explicit_forks,
            serial: plan.serial,
        }, idle)
    }
    fn execute_loop(self: Arc<Self>) {
        loop {
            let (id, plan, request, cancel, lease, budget) = {
                let mut state = self.state.lock().unwrap();
                loop {
                    if state.closing { return; }
                    let mut seen = BTreeSet::new();
                    let now = Instant::now();
                    let mut wake = None;
                    let mut allocation = None;
                    let mut blocked = Vec::new();
                    let host = crate::resources::host_resources();
                    let idle = state.cpu.idle_cores(host.logical_cores);
                    let position = state.ready.iter().position(|id| {
                        let Some(entry) = state.entries.get(id) else { return false };
                        let path = &entry.record.directory;
                        if !seen.insert(path) || state.active_checkouts.contains(path) { return false; }
                        if let Some(retry) = entry.retry_at.filter(|at| *at > now) {
                            wake = Some(wake.map_or(retry, |old: Instant| old.min(retry)));
                            return false;
                        }
                        allocation = Self::allocation(&state, entry.plan.as_ref().unwrap(),
                            entry.request.as_ref().unwrap(), &host, idle);
                        if allocation.is_none() {
                            let retry = now + Duration::from_millis(500);
                            wake = Some(wake.map_or(retry, |old| old.min(retry)));
                            if entry.record.state != "waiting_resources" { blocked.push(id.clone()); }
                            return false;
                        }
                        true
                    });
                    if !blocked.is_empty() { self.daemons.release_all(); }
                    for id in blocked {
                        self.update(&mut state, &id, |e| {
                            e.record.state = "waiting_resources".into();
                            e.admission_started.get_or_insert(now);
                        });
                    }
                    let Some(position) = position else {
                        state = match wake {
                            Some(at) => self.changed.wait_timeout(state, at.saturating_duration_since(Instant::now())).unwrap().0,
                            None => self.changed.wait(state).unwrap(),
                        };
                        continue;
                    };
                    let id = state.ready[position].clone();
                    let entry = state.entries.get_mut(&id).unwrap();
                    let lease = crate::git::CheckoutLease::acquire(&entry.record.directory);
                    if matches!(&lease, Err(e) if e.starts_with("checkout_busy:")) {
                        let first = entry.retry_at.is_none();
                        if let Some(start) = entry.blocked_since.take() {
                            entry.checkout_elapsed += now.duration_since(start);
                        }
                        let since = *entry.external_since.get_or_insert(now);
                        let delay = (now.duration_since(since) + Duration::from_millis(100)).min(Duration::from_secs(1));
                        entry.retry_at = Some(now + delay);
                        if first {
                            self.update(&mut state, &id, |e| e.record.state = "waiting_checkout".into());
                        }
                        continue;
                    }
                    let checkout_ms = entry.checkout_elapsed.as_millis() as u64 + entry.blocked_since.map(ms).unwrap_or(0);
                    let retry_ms = entry.external_since.map(ms).unwrap_or(0);
                    entry.record.timings.checkout_wait_ms = Some(checkout_ms);
                    entry.record.timings.checkout_retry_wait_ms = Some(retry_ms);
                    entry.record.timings.worker_wait_ms = entry.prepared.map(|at| ms(at).saturating_sub(checkout_ms + retry_ms + entry.admission_started.map(ms).unwrap_or(0)));
                    let plan = entry.plan.take().expect("queued job has a plan");
                    let request = entry.request.clone().expect("queued job has a request");
                    let cancel = entry.cancel.clone();
                    state.ready.remove(position);
                    state.active_checkouts.insert(plan.project.directory.clone());
                    let budget = allocation.unwrap();
                    let (cores, ram) = budget.claim();
                    state.active_allocated_cores.insert(id.clone(), cores);
                    state.active_allocated_ram_mb.insert(id.clone(), ram);
                    break (id, plan, request, cancel, lease, budget);
                }
            };
            let result = lease.and_then(|_lease| self.execute(&id, &plan, &request, &cancel, budget));
            match result {
                Ok((outcome, evidence, changed, quiet_maven)) => {
                    let code = outcome.exit_code;
                    let maven_incomplete = code == 0
                        && !quiet_maven
                        && outcome.saw_maven_banner
                        && !outcome.saw_build_success;
                    let abnormal = outcome.abnormal_exit
                        || (outcome.saw_build_failure && code == 0)
                        || maven_incomplete;
                    {
                        let mut state = self.state.lock().unwrap();
                        self.update(&mut state, &id, |entry| {
                            entry.record.exit_code = Some(code);
                            entry.record.evidence = evidence;
                            entry.record.forced =
                                entry.runner.as_ref().is_some_and(|r| r.status().forced);
                        });
                    }
                    let (state_name, error) = if cancel.load(Ordering::SeqCst) {
                        ("cancelled", None)
                    } else if abnormal {
                        let reason = if outcome.abnormal_exit {
                            "Un proceso del árbol Maven terminó de forma anormal; el resultado no puede darse por aprobado"
                        } else if outcome.saw_build_failure {
                            "Maven reportó BUILD FAILURE pero terminó con código 0; el resultado no puede darse por aprobado"
                        } else {
                            "Maven finalizó con código 0 sin completar el build (falta BUILD SUCCESS); el resultado no puede darse por aprobado"
                        };
                        ("interrupted", Some(reason.into()))
                    } else if changed {
                        (
                            "invalidated",
                            Some("Las entradas o condiciones cambiaron durante el trabajo".into()),
                        )
                    } else if code == 0 {
                        ("completed", None)
                    } else {
                        ("failed", None)
                    };
                    self.finish(&id, state_name, error);
                }
                Err(error) => {
                    let state = if cancel.load(Ordering::SeqCst) {
                        "cancelled"
                    } else if error.starts_with("invalidated:") {
                        "invalidated"
                    } else {
                        "failed"
                    };
                    self.finish(&id, state, Some(error));
                }
            }
            let mut state = self.state.lock().unwrap();
            state.active_checkouts.remove(&plan.project.directory);
            state.active_allocated_cores.remove(&id);
            state.active_allocated_ram_mb.remove(&id);
            state.account_checkout_wait();
            self.changed.notify_all();
        }
    }
    fn historical_ram_per_fork_mb(state: &State, project: &str) -> Option<u64> {
        let mut samples: Vec<(u64, u64, u32)> = state
            .entries
            .values()
            .filter(|entry| {
                entry.record.canonical_job_id.is_none()
                    && entry.record.project == project
                    && entry.record.kind == "test"
                    && terminal(&entry.record.state)
                    && entry.record.evidence.executed > 0
            })
            .filter_map(|entry| {
                let usage = entry.record.resource_usage.as_ref()?;
                let ws = usage.sampled_peak_private_working_set_bytes?;
                if ws == 0 {
                    return None;
                }
                let docker = if usage.docker_shared {
                    0
                } else {
                    usage.sampled_peak_docker_bytes.unwrap_or(0)
                };
                let total = ws.saturating_add(docker);
                let slots = entry
                    .record
                    .resource_budget
                    .as_ref()
                    .map(|budget| budget.effective_slots)
                    .unwrap_or(1)
                    .max(1);
                Some((entry.record.finished_at_ms.unwrap_or(0), total, slots))
            })
            .collect();
        samples.sort_by(|a, b| b.0.cmp(&a.0));
        samples.truncate(10);
        let pairs: Vec<(u64, u32)> = samples.into_iter().map(|(_, bytes, slots)| (bytes, slots)).collect();
        crate::resources::estimate_ram_per_fork_mb(&pairs)
    }
    fn execute(
        &self,
        id: &str,
        plan: &Plan,
        request: &Request,
        cancel: &Arc<AtomicBool>,
        budget: crate::resources::ResourceBudget,
    ) -> Result<(crate::engine::FiniteOutcome, Evidence, bool, bool)> {
        if cancel.load(Ordering::SeqCst) { return Err("Trabajo cancelado antes de iniciar Maven".into()); }
        let verification = Instant::now();
        let verified = crate::jobs::plan(&self.store, request, &self.inventory, &plan.input_roots)?;
        {
            let mut state = self.state.lock().unwrap();
            self.update(&mut state, id, |entry| {
                entry.record.timings.verification_ms = Some(ms(verification));
                entry.record.timings.pre_execution = Some(verified.observed);
            });
        }
        if verified.key != plan.key {
            return Err("invalidated: las entradas cambiaron mientras el trabajo esperaba".into());
        }
        let directory = self.directory(id);
        let cli = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .parent()
            .ok_or("Directorio de Soma inválido")?
            .join("soma-cli.exe");
        let (event_token, prepared) = {
            let state = self.state.lock().unwrap();
            let entry = state.entries.get(id).ok_or("Trabajo vencido")?;
            (entry.event_token.clone(), entry.prepared)
        };
        let mut args = apply_budget_args(&plan.args, &request.kind, &budget);
        args.push(format!("-Dsurefire.reportNameSuffix={id}"));
        // mvnd uses most cores unless told otherwise, which would exceed the budget.
        if plan.daemon && !has_threads_arg(&args) {
            args.push("-T".into());
            args.push(if request.kind == "test" && !budget.serial { budget.threads } else { 1 }.max(1).to_string());
        }
        let daemon = if plan.daemon && !args.iter().any(|arg| arg.starts_with("-Dmvnd.")) {
            let daemon = self.daemons.take(crate::daemons::key(&plan.wrapper, &plan.environment), id)?;
            // At mvnd's 100 ms heartbeat, a busy JVM can miss the default 3 s
            // deadline. Allow 15 s without retrying a potentially mutating build.
            if !custom_heartbeat(&args, &plan.environment, &plan.project.directory, Path::new(&plan.wrapper)) {
                args.push("-Dmvnd.maxLostKeepAlive=150".into());
            }
            args.push(daemon.argument());
            Some(daemon)
        } else {
            None
        };
        let quiet_maven = is_quiet_maven(&args);
        let payload = MavenRequest {
            executable: plan.wrapper.clone(),
            directory: plan.project.directory.clone(),
            args: args.clone(),
            soma_cli: cli.clone(),
            data_directory: self.store.home.clone(),
            job_id: id.into(),
            event_token,
            kind: request.kind.clone(),
            budget: budget.clone(),
        };
        let payload_path = directory.join("request.json");
        fs::write(
            &payload_path,
            serde_json::to_vec(&payload).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let command = if let Some(adapter) = &plan.adapter {
            let mut command = adapter.clone();
            command
                .args
                .extend(["-RequestFile".into(), payload_path.to_string_lossy().into()]);
            command.directory = Some(plan.project.directory.to_string_lossy().into());
            command
        } else {
            let mut command_args = vec![
                "__maven_child".into(),
                "--request".into(),
                payload_path.to_string_lossy().into(),
                "--".into(),
            ];
            command_args.extend(args);
            CommandSpec {
                executable: cli.to_string_lossy().into(),
                args: command_args,
                directory: Some(plan.project.directory.to_string_lossy().into()),
            }
        };
        let runner = Engine::finite(Store {
            home: directory.clone(),
        });
        {
            let mut state = self.state.lock().unwrap();
            let reserved = ACTIVE_LOG_BUDGET * state.active_checkouts.len() as u64;
            self.prune(&mut state, LOG_BUDGET.saturating_sub(reserved));
            self.update(&mut state, id, |entry| {
                entry.record.state = "waiting_resources".into();
                entry.record.timings.soma_queue_ms = prepared.map(|at| ms(at).saturating_sub(entry.admission_started.map(ms).unwrap_or(0)));
                entry.record.resource_budget = Some(budget);
                entry.admission_started.get_or_insert_with(Instant::now);
                entry.runner = Some(runner.clone());
            });
        }
        if cancel.load(Ordering::SeqCst) {
            return Err("Trabajo cancelado antes de iniciar Maven".into());
        }
        let clock = Instant::now();
        struct ActiveTestGuard(Option<Arc<AtomicUsize>>);
        impl Drop for ActiveTestGuard {
            fn drop(&mut self) {
                if let Some(counter) = &self.0 {
                    counter.fetch_sub(1, Ordering::SeqCst);
                }
            }
        }
        let test_counter = if request.kind == "test" {
            self.active_test_jobs.fetch_add(1, Ordering::SeqCst);
            Some(self.active_test_jobs.clone())
        } else {
            None
        };
        let _active_test_guard = ActiveTestGuard(test_counter.clone());
        let result = runner.execute_finite(command, &plan.environment, cancel, test_counter,
            daemon.as_ref().map(|daemon| daemon.tree.clone()));
        if let Some(daemon) = daemon {
            if result.is_ok() { self.daemons.put(daemon); }
        }
        {
            let mut state = self.state.lock().unwrap();
            self.update(&mut state, id, |entry| {
                entry.record.resource_usage = runner.status().resource_usage.pop().map(|mut usage| {
                    usage.phase = request.kind.clone();
                    usage
                });
                entry.record.timings.adapter_and_maven_ms = Some(ms(clock));
                entry.record.timings.maven_ms = entry.maven_started.map(ms);
            });
        }
        let outcome = result?;
        let clock = Instant::now();
        let mut evidence = reports::collect(&plan.modules, id, request.kind == "test");
        // Environment values are never serialized; mask known credentials in bounded failure details.
        for detail in &mut evidence.details {
            for (key, value) in &plan.environment {
                if value.len() >= 4
                    && ["PASSWORD", "SECRET", "TOKEN", "PRIVATE_KEY", "ACCESS_KEY"]
                        .iter()
                        .any(|s| key.contains(s))
                {
                    detail.message = detail.message.replace(value, "<redacted>");
                }
            }
            if detail.message.len() > 2048 {
                let mut end = 2048;
                while !detail.message.is_char_boundary(end) {
                    end -= 1;
                }
                detail.message.truncate(end);
            }
        }
        let collection_ms = ms(clock);
        let verified = crate::jobs::plan(&self.store, request, &self.inventory, &plan.input_roots);
        let changed = verified.as_ref().map(|p| p.key != plan.key).unwrap_or(true);
        {
            let mut state = self.state.lock().unwrap();
            self.update(&mut state, id, |entry| {
                entry.record.timings.evidence_ms = Some(ms(clock));
                entry.record.timings.report_collection_ms = Some(collection_ms);
                entry.record.timings.final_verification = verified.ok().map(|p| p.observed);
            });
        }
        Ok((outcome, evidence, changed, quiet_maven))
    }
    pub fn started(&self, id: &str, token: &str, args: Vec<String>) -> Value {
        if args.len() > 300 || args.iter().map(String::len).sum::<usize>() > 56 * 1024 {
            return crate::error("Argumentos efectivos demasiado grandes");
        }
        let mut state = self.state.lock().unwrap();
        let Some(entry) = state.entries.get(id) else {
            return crate::error("Trabajo no encontrado");
        };
        if entry.event_token != token
            || entry.plan.is_some()
            || entry.maven_started.is_some()
            || entry.cancel.load(Ordering::SeqCst)
            || entry.record.state != "waiting_resources"
        {
            return crate::error("Evento de trabajo inválido");
        }
        self.update(&mut state, id, |entry| {
            entry.maven_started = Some(Instant::now());
            entry.record.effective_maven_args = Some(safe_args(&args));
            entry.record.state = "running".into();
            entry.record.timings.resource_wait_ms = entry.admission_started.map(ms);
        });
        json!({"ok":true})
    }
    pub fn logs(&self, id: &str, request: &Value) -> Value {
        let response = self.status(id);
        job_logs(&self.store, response, request)
    }
    fn prune(&self, state: &mut State, log_budget: u64) {
        let retry_history = state.history_error.take().is_some();
        let mut aliases = state
            .entries
            .iter()
            .filter(|(_, e)| e.record.canonical_job_id.is_some())
            .map(|(id, e)| (e.record.created_at_ms, id.clone()))
            .collect::<Vec<_>>();
        aliases.sort();
        let needs_history = retry_history || aliases.len() > ALIASES
            || state.entries.values().filter(|e| terminal(&e.record.state) && e.record.canonical_job_id.is_none()).count() > HISTORY;
        if needs_history && (retry_history || state.archive.is_none()) {
            match crate::job_history::Archive::open(&self.store) {
                Ok(history) => state.archive = Some(history),
                Err(error) => { state.history_error = Some(error); state.archive = None; }
            }
        }
        let history = &mut state.archive;
        for (_, id) in aliases.iter().take(aliases.len().saturating_sub(ALIASES)) {
            let Some(history) = history.as_mut() else { break; };
            if let Some(entry) = state.entries.get(id) {
                if let Err(error) = history.retain(&entry.record) { state.history_error = Some(error); break; }
            }
            state.entries.remove(id);
            self.remove_files(id, true);
        }
        let mut finished = state
            .entries
            .iter()
            .filter(|(_, e)| terminal(&e.record.state) && e.record.canonical_job_id.is_none())
            .map(|(id, e)| (e.record.created_at_ms, id.clone()))
            .collect::<Vec<_>>();
        finished.sort();
        for (_, id) in finished.iter().take(finished.len().saturating_sub(HISTORY)) {
            if state.history_error.is_some() { break; }
            let Some(history) = history.as_mut() else { break; };
            let aliases = state
                .entries
                .iter()
                .filter(|(_, e)| e.record.canonical_job_id.as_deref() == Some(id))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            for alias in aliases.into_iter().chain(std::iter::once(id.clone())) {
                if let Some(entry) = state.entries.get(&alias) {
                    if let Err(error) = history.retain(&entry.record) { state.history_error = Some(error); break; }
                }
                state.entries.remove(&alias);
                self.remove_files(&alias, true);
            }
        }
        let total = || {
            state
                .entries
                .keys()
                .map(|id| log_size(&self.directory(id)))
                .sum::<u64>()
        };
        let mut bytes = total();
        for (_, id) in &finished {
            if bytes <= log_budget {
                break;
            }
            let size = log_size(&self.directory(id));
            self.remove_files(id, false);
            bytes = bytes.saturating_sub(size);
        }
        state.preparing.retain(|id| {
            state
                .entries
                .get(id)
                .is_some_and(|e| !terminal(&e.record.state))
        });
        state.ready.retain(|id| {
            state
                .entries
                .get(id)
                .is_some_and(|e| !terminal(&e.record.state))
        });
        state.account_checkout_wait();
    }
    fn remove_files(&self, id: &str, metadata: bool) {
        if !valid_id(id) {
            return;
        }
        let directory = self.directory(id);
        for name in ["current.log", "previous-1.log", "previous-2.log"] {
            let _ = fs::remove_file(directory.join("logs").join(name));
        }
        let _ = fs::remove_dir(directory.join("logs"));
        if metadata {
            for name in ["result.json", "result.json.tmp", "request.json"] {
                let _ = fs::remove_file(directory.join(name));
            }
            for name in ["observations.json", "observations.tmp", "rotation.pending"] {
                let _ = fs::remove_file(directory.join("logs").join(name));
            }
            let _ = fs::remove_dir(directory.join("logs"));
            let _ = fs::remove_dir(directory);
        }
    }
    pub fn offline(store: &Store, id: &str, tail: Option<usize>) -> Value {
        if !valid_id(id) {
            return crate::error("ID de trabajo inválido");
        }
        let read = |id: &str| -> Result<Record> {
            read_json::<Record>(&store.home.join("jobs").join(id).join("result.json"))
                .or_else(|_| crate::job_history::read(store, id))
                .and_then(|record| if record.job_id == id { Ok(record) } else { Err("Identidad de trabajo inválida".into()) })
        };
        let mut record = match read(id) {
            Ok(r) => r,
            Err(e) => return crate::error(e),
        };
        if let Some(canonical) = record.canonical_job_id.clone() {
            if !valid_id(&canonical) {
                return crate::error("ID compartido inválido");
            }
            record = match read(&canonical) {
                Ok(r) => r,
                Err(e) => return crate::error(e),
            };
        }
        if let Some(tail) = tail {
            return job_logs(store, Self::offline(store, &record.job_id, None), &json!({"tail":tail}));
        }
        let owner_unavailable = !terminal(&record.state);
        let archived = !store.home.join("jobs").join(&record.job_id).join("result.json").is_file();
        let logs_retained = ["current.log", "previous-1.log", "previous-2.log"].iter()
            .any(|name| store.home.join("jobs").join(&record.job_id).join("logs").join(name).is_file());
        json!({"ok":true,"job_id":record.job_id,"job":record,"owner_unavailable":owner_unavailable,
            "archived":archived,"historical":true,"details_retained":!archived,"logs_retained":logs_retained})
    }
    pub fn offline_list(store: &Store) -> Value {
        let mut records = Vec::new();
        if let Ok(entries) = fs::read_dir(store.home.join("jobs")) {
            for entry in entries.flatten() {
                if records.len() >= 1000 { break; }
                if !entry.path().join("result.json").is_file() { continue; }
                let id = entry.file_name().to_string_lossy().into_owned();
                if !valid_id(&id) {
                    continue;
                }
                let value = Self::offline(store, &id, None);
                if value["ok"] == true
                    && value["job"]["canonical_job_id"].is_null()
                    && value["job_id"] == id
                {
                    let mut record = value["job"].clone();
                    for key in ["archived", "historical", "details_retained", "logs_retained"] {
                        record[key] = value[key].clone();
                    }
                    records.push(record);
                }
            }
        }
        let concurrency = worker_count(store.load().ok().and_then(|settings| settings.job_concurrency));
        json!({"ok":true,"jobs":records,"owner_unavailable":true,"concurrency":concurrency,
            "retained_limit":HISTORY,"log_budget_bytes":LOG_BUDGET})
    }
    pub fn offline_logs(store: &Store, id: &str, request: &Value) -> Value {
        job_logs(store, Self::offline(store, id, None), request)
    }
}
// Old stores may contain a directory with only an empty observation journal.
fn reconcile_empty_job(dir: &Path) {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    fn contains_only(dir: &Path, name: &str) -> bool {
        let Ok(meta) = fs::symlink_metadata(dir) else { return false };
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 { return false; }
        let Ok(mut entries) = fs::read_dir(dir) else { return false };
        matches!(entries.next(), Some(Ok(e)) if e.file_name() == name) && entries.next().is_none()
    }
    let logs = dir.join("logs");
    if !contains_only(dir, "logs") || !contains_only(&logs, "observations.json") { return; }
    let path = logs.join("observations.json");
    let Ok(meta) = fs::symlink_metadata(&path) else { return };
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || meta.len() > 1024 { return; }
    if let Ok(journal) = read_json::<Value>(&path) {
        if journal["operations"].as_array().is_some_and(Vec::is_empty) && journal["base"] == 0
            && journal["stream"].is_string() && fs::remove_file(path).is_ok() {
            let _ = fs::remove_dir(logs);
            let _ = fs::remove_dir(dir);
        }
    }
}
fn log_size(directory: &Path) -> u64 {
    ["current.log", "previous-1.log", "previous-2.log"]
        .iter()
        .filter_map(|name| fs::metadata(directory.join("logs").join(name)).ok())
        .map(|m| m.len())
        .sum()
}
fn job_logs(store: &Store, response: Value, request: &Value) -> Value {
    if response["ok"] != true { return response; }
    let id = response["job_id"].as_str().unwrap_or("");
    if !valid_id(id) { return crate::error("ID de trabajo inválido"); }
    let directory = store.home.join("jobs").join(id).join("logs");
    let finished = terminal(response["job"]["state"].as_str().unwrap_or(""));
    let has_logs = ["current.log", "previous-1.log", "previous-2.log"].iter().any(|name| directory.join(name).is_file());
    if response["archived"] == true || (finished && !has_logs) {
        return json!({"ok":false,"code":"job_logs_unavailable","job_id":id,
            "error":"Los logs ya no están retenidos; la metadata del resultado sigue disponible",
            "next_action":"inspect_job_result"});
    }
    let mut scoped = request.clone();
    scoped["operation"] = Value::Null;
    if scoped["after"].is_null() {
        scoped["tail"] = json!(request["tail"].as_u64().unwrap_or(200).min(2000));
    }
    let mut value = crate::observation::logs(&directory, &scoped, None);
    value["job_id"] = json!(id);
    value["attribution"] = json!("job");
    value["historical"] = json!(finished || response["owner_unavailable"] == true);
    value
}
pub fn maven_child() -> i32 {
    unsafe extern "system" fn control(event: u32) -> i32 {
        if event == windows_sys::Win32::System::Console::CTRL_C_EVENT {
            1
        } else {
            0
        }
    }
    let args = std::env::args().skip(2).collect::<Vec<_>>();
    let Some(index) = args.iter().position(|s| s == "--request") else {
        return 125;
    };
    let Some(path) = args.get(index + 1) else {
        return 125;
    };
    let Ok(request) = read_json::<MavenRequest>(Path::new(path)) else {
        return 125;
    };
    let Some(split) = args.iter().position(|s| s == "--") else {
        return 125;
    };
    let event = crate::ipc::request(
        &Store {
            home: request.data_directory,
        },
        &json!({"command":"job_started","job":request.job_id,"token":request.event_token,"args":args[split+1..]}),
    );
    if event.as_ref().map(|e| e["ok"] != true).unwrap_or(true) {
        return 130;
    }
    // Wait for Maven's own console shutdown instead of exiting the proxy first.
    unsafe {
        crate::worker::keep_standard_handles_private();
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(control), 1);
    }
    match std::process::Command::new(request.executable)
        .args(&args[split + 1..])
        .current_dir(request.directory)
        .status()
    {
        Ok(code) => code.code().unwrap_or(1),
        Err(_) => {
            eprintln!("No se pudo iniciar el Maven Wrapper del checkout");
            126
        }
    }
}

fn parse_selected_module_count(args: &[String], reactor_modules: usize) -> u32 {
    let mut selected = None::<u32>;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let value = if matches!(arg, "-pl" | "--projects") {
            i += 1;
            args.get(i).map(String::as_str)
        } else {
            arg.strip_prefix("--projects=")
                .or_else(|| arg.strip_prefix("-pl="))
        };
        if let Some(list) = value {
            let count = list
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty() && !item.starts_with('!'))
                .count() as u32;
            if count > 0 {
                selected = Some(count);
            }
        }
        i += 1;
    }
    let reactor = reactor_modules.min(u32::MAX as usize) as u32;
    selected.map(|n| n.min(reactor.max(1))).unwrap_or(reactor)
}

fn parse_explicit_threads(args: &[String], logical_cores: u32) -> Option<u32> {
    let mut i = 0;
    let mut last = None;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-T" | "--threads") {
            if let Some(next) = args.get(i + 1) {
                if let Some(n) = crate::resources::parse_maven_count(next, logical_cores) {
                    last = Some(n);
                }
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--threads=") {
            if let Some(n) = crate::resources::parse_maven_count(val, logical_cores) {
                last = Some(n);
            }
        } else if let Some(val) = arg.strip_prefix("-T").filter(|v| !v.is_empty()) {
            if let Some(n) = crate::resources::parse_maven_count(val, logical_cores) {
                last = Some(n);
            }
        }
        i += 1;
    }
    last
}

fn parse_explicit_forks(args: &[String], logical_cores: u32) -> Option<u32> {
    let mut i = 0;
    let mut last = None;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(val) = arg
            .strip_prefix("-DforkCount=")
            .or_else(|| arg.strip_prefix("--define=forkCount="))
        {
            if let Some(n) = crate::resources::parse_maven_count(val, logical_cores) {
                last = Some(n);
            }
        } else if matches!(arg, "-D" | "--define") {
            if let Some(val) = args.get(i + 1).and_then(|next| next.strip_prefix("forkCount=")) {
                if let Some(n) = crate::resources::parse_maven_count(val, logical_cores) {
                    last = Some(n);
                }
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    last
}

fn has_threads_arg(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "-T"
            || arg == "--threads"
            || arg.starts_with("--threads=")
            || (arg.starts_with("-T") && arg.len() > 2)
    })
}

fn has_reuse_forks_arg(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg.starts_with("-DreuseForks=") || arg.starts_with("--define=reuseForks=") {
            return true;
        }
        if matches!(arg, "-D" | "--define")
            && args
                .get(i + 1)
                .is_some_and(|next| next.starts_with("reuseForks="))
        {
            return true;
        }
        i += 1;
    }
    false
}

fn custom_heartbeat(args: &[String], env: &BTreeMap<String, String>, dir: &Path, mvnd: &Path) -> bool {
    let configured = |s: &str| s.contains("mvnd.maxLostKeepAlive") || s.contains("mvnd.keepAlive");
    if args.iter().any(|s| configured(s)) || env.contains_key("MVND_PROPERTIES_PATH")
        || ["MVND_OPTS", "MAVEN_OPTS", "MAVEN_ARGS", "JAVA_TOOL_OPTIONS", "JDK_JAVA_OPTIONS"]
            .iter().any(|key| env.get(*key).is_some_and(|s| configured(s)))
    {
        return true;
    }
    // CLI properties take precedence over mvnd's project, user and installation defaults.
    let home = env.get("MVND_HOME").map(Path::new).or_else(|| mvnd.parent()?.parent());
    // mvnd walks up from a registered submodule to the nearest .mvn directory.
    let reactor = dir.ancestors().find(|p| p.join(".mvn").is_dir()).unwrap_or(dir);
    [
        Some(reactor.join(".mvn/mvnd.properties")),
        Some(reactor.join(".mvn/maven.config")),
        env.get("USERPROFILE").map(|p| Path::new(p).join(".m2/mvnd.properties")),
        home.map(|p| p.join("conf/mvnd.properties")),
    ].into_iter().flatten().any(|path| match fs::read_to_string(path) {
        Ok(text) => text.lines().map(str::trim_start)
            .any(|line| !line.starts_with(['#', '!']) && configured(line)),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    })
}

fn has_fork_count_arg(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg.starts_with("-DforkCount=") || arg.starts_with("--define=forkCount=") {
            return true;
        }
        if matches!(arg, "-D" | "--define")
            && args
                .get(i + 1)
                .is_some_and(|next| next.starts_with("forkCount="))
        {
            return true;
        }
        i += 1;
    }
    false
}

fn strip_serial_overrides(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg.starts_with("-DforkCount=")
            || arg.starts_with("--define=forkCount=")
            || arg.starts_with("--threads=")
            || (arg.starts_with("-T") && arg.len() > 2)
        {
            i += 1;
            continue;
        }
        if matches!(arg, "-T" | "--threads") {
            i += 2;
            continue;
        }
        if matches!(arg, "-D" | "--define")
            && args
                .get(i + 1)
                .is_some_and(|next| next.starts_with("forkCount="))
        {
            i += 2;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

fn is_quiet_maven(args: &[String]) -> bool {
    args.iter()
        .any(|arg| matches!(arg.as_str(), "-q" | "--quiet" | "-v" | "--version" | "-h" | "--help"))
}

pub(crate) fn apply_budget_args(
    args: &[String],
    kind: &str,
    budget: &crate::resources::ResourceBudget,
) -> Vec<String> {
    let mut out = if kind == "test" && budget.serial {
        strip_serial_overrides(args)
    } else {
        args.to_vec()
    };
    if kind == "build" {
        if !has_threads_arg(&out) {
            if let Some(threads) = &budget.build_threads {
                out.push("-T".into());
                out.push(threads.clone());
            }
        }
    } else if budget.serial {
        out.push("-DforkCount=1".into());
        if !has_reuse_forks_arg(&out) {
            out.push("-DreuseForks=true".into());
        }
    } else {
        if !has_threads_arg(&out) && budget.threads > 1 {
            out.push("-T".into());
            out.push(budget.threads.to_string());
        }
        if !has_fork_count_arg(&out) {
            out.push(format!("-DforkCount={}", budget.forks));
        }
        if !has_reuse_forks_arg(&out) {
            out.push("-DreuseForks=true".into());
        }
    }
    out
}

#[cfg(test)]
mod budget_arg_tests {
    use super::*;
    use crate::resources::ResourceBudget;

    fn sample_budget(threads: u32, forks: u32, serial: bool, build_threads: Option<&str>) -> ResourceBudget {
        ResourceBudget {
            slots: threads * forks,
            threads,
            forks,
            effective_threads: threads,
            effective_forks: forks,
            effective_slots: threads * forks,
            build_threads: build_threads.map(str::to_owned),
            serial,
            parallel_safe: !serial,
            max_forks: None,
            free_ram_mb: 10240,
            active_reserved_ram_mb: 0,
            reserve_ram_mb: 3584,
            ram_per_fork_mb: 1536,
            ram_per_fork_source: "default".into(),
            free_cores: 12,
            priority: "below_normal".into(),
        }
    }

    #[test]
    fn injects_threads_and_fork_count_for_tests_without_overriding_explicit_values() {
        let single = sample_budget(1, 4, false, None);
        let injected = apply_budget_args(&["test".into()], "test", &single);
        assert_eq!(injected, vec!["test", "-DforkCount=4", "-DreuseForks=true"]);

        let multi = sample_budget(3, 3, false, None);
        let injected_multi = apply_budget_args(&["verify".into()], "test", &multi);
        assert_eq!(
            injected_multi,
            vec!["verify", "-T", "3", "-DforkCount=3", "-DreuseForks=true"]
        );

        let preserved = apply_budget_args(
            &[
                "-T2".into(),
                "-DforkCount=2".into(),
                "-DreuseForks=false".into(),
                "test".into(),
            ],
            "test",
            &multi,
        );
        assert_eq!(
            preserved,
            vec!["-T2", "-DforkCount=2", "-DreuseForks=false", "test"]
        );
    }

    #[test]
    fn serial_overrides_existing_fork_count_and_threads() {
        let budget = sample_budget(1, 1, true, None);
        let result = apply_budget_args(
            &["-T".into(), "3".into(), "-DforkCount=4".into(), "verify".into()],
            "test",
            &budget,
        );
        assert_eq!(result, vec!["verify", "-DforkCount=1", "-DreuseForks=true"]);
    }

    #[test]
    fn build_adds_threads_when_absent_and_preserves_explicit_threads() {
        let budget = sample_budget(12, 1, false, Some("1C"));
        let injected = apply_budget_args(&["compile".into()], "build", &budget);
        assert_eq!(injected, vec!["compile", "-T", "1C"]);

        let preserved = apply_budget_args(&["-T2".into(), "compile".into()], "build", &budget);
        assert_eq!(preserved, vec!["-T2", "compile"]);
    }

    #[test]
    fn selected_module_count_uses_pl_targets_when_present() {
        let single = ["-pl", "application", "-am", "test"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(parse_selected_module_count(&single, 24), 1);

        let two = ["--projects=commons,application", "test"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(parse_selected_module_count(&two, 24), 2);

        let full = ["verify"].into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(parse_selected_module_count(&full, 24), 24);
    }
}
