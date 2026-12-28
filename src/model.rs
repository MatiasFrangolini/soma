use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

pub type Result<T> = std::result::Result<T, String>;

// Serialize Soma's read/modify/write transactions across GUI owners and CLIs.
// External editors are detected by the byte comparison before replacement.
struct SettingsLock(windows_sys::Win32::Foundation::HANDLE);
impl SettingsLock {
    fn acquire(path: &Path) -> Result<Self> {
        use windows_sys::Win32::{Foundation::*, System::Threading::*};
        let key = format!("{:x}", Sha256::digest(path.to_string_lossy().to_lowercase().as_bytes()));
        let name = crate::wide(&format!("Local\\SomaSettings-{key}"));
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if handle.is_null() { return Err("No se pudo proteger projects.json".into()); }
            match WaitForSingleObject(handle, 5000) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self(handle)),
                _ => { CloseHandle(handle); Err("Otra operación está editando projects.json".into()) }
            }
        }
    }
}
impl Drop for SettingsLock {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::Threading::ReleaseMutex(self.0);
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default = "version")]
    pub schema_version: u32,
    #[serde(default)]
    pub projects: Vec<Project>,
    #[serde(default)]
    pub maven_adapter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_adapter: Option<CommandSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_concurrency: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_ram_reserve_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maven_daemon: Option<bool>,
}
fn is_false(value: &bool) -> bool { !*value }
impl Default for Settings {
    fn default() -> Self {
        Self { schema_version: 1, projects: vec![], maven_adapter: None,
            job_adapter: None, job_concurrency: None, job_ram_reserve_mb: None,
            maven_daemon: None }
    }
}
fn version() -> u32 {
    1
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub directory: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_worktree: Option<PathBuf>,
    pub configs: Vec<Config>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub test_configs: Vec<TestConfig>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub env_file: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub jdk: Option<String>,
    #[serde(default = "default_inputs")]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub input_excludes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_safe: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_forks: Option<u32>,
}
impl TestConfig {
    pub fn context(&self) -> Config {
        Config {
            id: self.id.clone(),
            name: self.name.clone(),
            env_file: self.env_file.clone(),
            env: self.env.clone(),
            jdk: self.jdk.clone(),
            inputs: self.inputs.clone(),
            input_excludes: self.input_excludes.clone(),
            profiles: vec![],
            config_files: vec![],
            build: None,
            run: RunSpec::Command { executable: "mvnw.cmd".into(), args: vec![] },
            readiness: None,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub env_file: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub jdk: Option<String>,
    #[serde(default)]
    pub profiles: Vec<String>,
    #[serde(default)]
    pub config_files: Vec<String>,
    #[serde(default)]
    pub build: Option<CommandSpec>,
    pub run: RunSpec,
    #[serde(default = "default_inputs")]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub input_excludes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<crate::readiness::Readiness>,
}
fn default_inputs() -> Vec<String> {
    vec![".".into()]
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JavaPreset {
    pub id: String,
    pub name: String,
    pub jvm_args: Vec<String>,
}
impl JavaPreset {
    pub fn optimized() -> Result<Self> {
        serde_json::from_str(include_str!("../presets/jvm-optimized.json"))
            .map_err(|e| format!("Preset JVM integrado inválido: {e}"))
    }
    pub fn all() -> Result<[Self; 2]> {
        let compact = serde_json::from_str(include_str!("../presets/jvm-compact.json"))
            .map_err(|e| format!("Preset JVM integrado inválido: {e}"))?;
        Ok([Self::optimized()?, compact])
    }
    fn configure(&self, mut source: Config) -> Result<Config> {
        let RunSpec::JavaJar { jvm_args, cds, .. } = &mut source.run else {
            return Err("El preset JVM requiere una configuración java_jar".into());
        };
        source.id = self.id.clone();
        source.name = self.name.clone();
        *cds = true;
        if self.id == "jvm-compact" {
            jvm_args.retain(|arg| !["-XX:ActiveProcessorCount=", "-XX:+UseCompactObjectHeaders", "-XX:-UseCompactObjectHeaders"]
                .iter().any(|prefix| arg.starts_with(prefix)));
        }
        jvm_args.retain(|arg| ![
            "-Xms", "-Xmx", "-XX:InitialHeapSize=", "-XX:MaxHeapSize=", "-XX:MinHeapSize=",
            "-XX:MinHeapFreeRatio=", "-XX:MaxHeapFreeRatio=", "-XX:G1PeriodicGCInterval=",
            "-XX:+UseG1GC", "-XX:-UseG1GC", "-XX:+UseSerialGC", "-XX:+UseParallelGC",
            "-XX:+UseZGC", "-XX:+UseShenandoahGC", "-XX:+UseEpsilonGC",
            "-XX:+TieredCompilation", "-XX:-TieredCompilation", "-XX:TieredStopAtLevel=",
            "-XX:ReservedCodeCacheSize=", "-XX:+UseStringDeduplication", "-XX:-UseStringDeduplication",
            "-XX:SoftRefLRUPolicyMSPerMB=",
        ].iter().any(|prefix| arg.starts_with(prefix)));
        jvm_args.extend(self.jvm_args.clone());
        Ok(source)
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub executable: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub directory: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RunSpec {
    JavaJar {
        artifact: String,
        #[serde(default)]
        snapshot: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        cds: bool,
        #[serde(default)]
        jvm_args: Vec<String>,
        #[serde(default)]
        args: Vec<String>,
    },
    Command {
        executable: String,
        #[serde(default)]
        args: Vec<String>,
    },
}
#[derive(Clone)]
pub struct Store {
    pub home: PathBuf,
}
impl Store {
    pub fn from_args() -> Self {
        let args: Vec<String> = std::env::args().collect();
        let supplied = args
            .windows(2)
            .find(|a| a[0] == "--data-dir")
            .map(|a| PathBuf::from(&a[1]));
        let home = supplied
            .or_else(|| std::env::var_os("SOMA_HOME").map(PathBuf::from))
            .or_else(|| std::env::var_os("RUNLOCAL_HOME").map(PathBuf::from))
            .unwrap_or_else(|| {
                let exe = std::env::current_exe().unwrap();
                let directory = exe.parent().unwrap();
                let home = directory.join("Soma-data");
                let legacy = directory.join("RunLocal-data");
                if home.exists() {
                    home
                } else if legacy.join("projects.json").is_file() {
                    legacy
                } else {
                    std::env::var_os("USERPROFILE")
                        .map(PathBuf::from)
                        .map(|p| p.join(".soma"))
                        .unwrap_or(home)
                }
            });
        let home = if home.is_absolute() {
            home
        } else {
            std::env::current_dir().unwrap().join(home)
        };
        Self {
            home: plain(fs::canonicalize(&home).unwrap_or(home)),
        }
    }
    pub fn initialize(&self) -> Result<()> {
        fs::create_dir_all(self.home.join("logs")).map_err(|e| e.to_string())?;
        fs::create_dir_all(self.home.join("builds")).map_err(|e| e.to_string())?;
        let _guard = SettingsLock::acquire(&self.path())?;
        let installed_home =
            std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".soma"));
        if installed_home.as_ref() == Some(&self.home) && !self.path().exists() {
            if let Some(legacy) =
                std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Soma"))
            {
                if legacy.join("projects.json").is_file() {
                    for name in ["current.log", "previous-1.log", "previous-2.log"] {
                        let source = legacy.join("logs").join(name);
                        if source.is_file() {
                            fs::copy(source, self.home.join("logs").join(name))
                                .map_err(|e| e.to_string())?;
                        }
                    }
                    let mut settings: Settings = serde_json::from_slice(
                        &fs::read(legacy.join("projects.json")).map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?;
                    if let Some(adapter) = settings.maven_adapter.clone() {
                        let source = PathBuf::from(&adapter);
                        let legacy_plain =
                            plain(fs::canonicalize(&legacy).unwrap_or(legacy.clone()));
                        let source_plain =
                            plain(fs::canonicalize(&source).unwrap_or(source.clone()));
                        if source_plain.parent() == Some(legacy_plain.as_path()) && source.is_file()
                        {
                            let target = self.home.join(source.file_name().unwrap());
                            fs::copy(&source, &target).map_err(|e| e.to_string())?;
                            let replacement = target.to_string_lossy().to_string();
                            settings.maven_adapter = Some(replacement.clone());
                            for project in &mut settings.projects {
                                for config in &mut project.configs {
                                    if let Some(build) = &mut config.build {
                                        for arg in &mut build.args {
                                            if arg == &adapter {
                                                *arg = replacement.clone();
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    self.save(&settings)?;
                }
            }
        }
        if !self.path().exists() {
            self.save(&Settings {
                schema_version: 1,
                ..Default::default()
            })?;
        }
        Ok(())
    }
    pub fn path(&self) -> PathBuf {
        self.home.join("projects.json")
    }
    pub fn load(&self) -> Result<Settings> {
        let raw = fs::read(self.path()).map_err(|e| e.to_string())?;
        let value: Settings = serde_json::from_slice(&raw).map_err(|error| {
            let reason = match error.classify() {
                serde_json::error::Category::Data => "tipos o campos no admitidos",
                serde_json::error::Category::Syntax => "sintaxis inválida",
                serde_json::error::Category::Eof => "contenido incompleto",
                serde_json::error::Category::Io => "error de lectura",
            };
            // A serde type error may embed the offending value, including an
            // environment secret. Location and category suffice for diagnosis.
            format!("projects.json inválido: {reason}, línea {}, columna {}", error.line(), error.column())
        })?;
        if value.schema_version != 1 {
            return Err("schema_version debe ser 1".into());
        }
        if value.job_concurrency == Some(0) {
            return Err("job_concurrency debe ser mayor que cero".into());
        }
        let mut ids = std::collections::HashSet::new();
        for p in &value.projects {
            validate_id(&p.id)?;
            if !ids.insert(p.id.clone()) {
                return Err("ID de proyecto duplicado".into());
            }
            if !p.directory.is_absolute() {
                return Err(format!("{}: directory debe ser absoluto", p.id));
            }
            let mut configs = std::collections::HashSet::new();
            let mut test_configs = std::collections::HashSet::new();
            for config in &p.test_configs {
                validate_id(&config.id)?;
                if !test_configs.insert(config.id.clone()) {
                    return Err("ID de configuración de pruebas duplicado".into());
                }
                if config.max_forks == Some(0) {
                    return Err(format!("{}/{}: max_forks debe ser al menos 1", p.id, config.id));
                }
            }
            for c in &p.configs {
                validate_id(&c.id)?;
                if !configs.insert(c.id.clone()) {
                    return Err("ID de configuración duplicado".into());
                }
                if let Some(ready) = &c.readiness {
                    ready.target()?;
                }
            }
        }
        Ok(value)
    }
    pub fn save(&self, value: &Settings) -> Result<()> {
        let _guard = SettingsLock::acquire(&self.path())?;
        let temp = self.home.join("projects.json.tmp");
        fs::write(&temp, serde_json::to_vec_pretty(value).unwrap()).map_err(|e| e.to_string())?;
        fs::rename(temp, self.path()).map_err(|e| e.to_string())
    }
    pub fn apply_preset(&self, project: &str, preset: &str, from: Option<&str>) -> Result<bool> {
        let _guard = SettingsLock::acquire(&self.path())?;
        let mut preset_config = JavaPreset::all()?.into_iter().find(|p| p.id == preset)
            .ok_or("Preset no encontrado; usá presets")?;
        let mut settings = self.load()?;
        let project = settings.projects.iter_mut().find(|p| p.id == project)
            .ok_or("Proyecto no encontrado")?;
        if project.configs.iter().any(|c| c.id == preset) { return Ok(false); }
        let source = project.configs.iter().find(|c| match from {
            Some(id) => c.id == id,
            None => matches!(c.run, RunSpec::JavaJar { .. }),
        }).ok_or("No se encontró la configuración Java de origen")?.clone();
        // Compact headers require HotSpot 25 without experimental flags. A PATH-only
        // installation can resolve to another JDK when the profile is launched.
        if preset == "jvm-compact" && !source.jdk.as_deref()
            .and_then(|jdk| jdk_major_version(&resolve(project, jdk))).is_some_and(|v| v >= 25)
        {
            preset_config.jvm_args.retain(|a| a != "-XX:+UseCompactObjectHeaders");
        }
        project.configs.push(preset_config.configure(source)?);
        self.save(&settings)?;
        Ok(true)
    }
    pub fn find(&self, project: &str, config: Option<&str>) -> Result<(Project, Config)> {
        let s = self.load()?;
        let p = s
            .projects
            .into_iter()
            .find(|p| p.id == project)
            .ok_or("Proyecto no encontrado")?;
        let c = p
            .configs
            .iter()
            .find(|c| config.map(|v| c.id == v).unwrap_or(true))
            .cloned()
            .ok_or("Configuración no encontrada")?;
        if !p.directory.is_dir() {
            return Err("El directorio del proyecto no existe".into());
        }
        Ok((p, c))
    }
    pub fn project_at(&self, directory: &Path) -> Result<String> {
        let path = plain(fs::canonicalize(directory).map_err(|_| "El directorio no existe")?);
        let settings = self.load()?;
        settings
            .projects
            .iter()
            .find(|p| p.directory == path)
            .or_else(|| {
                settings
                    .projects
                    .iter()
                    .find(|p| crate::git::same_project(&p.directory, &path))
            })
            .map(|p| p.id.clone())
            .ok_or_else(|| "Proyecto no registrado: usá add --path DIRECTORIO".into())
    }
    pub(crate) fn test_target(&self, directory: &Path, config: &str) -> Result<(Settings, Project, TestConfig)> {
        let directory = plain(fs::canonicalize(directory).map_err(|_| "El checkout no existe")?);
        let settings = self.load()?;
        let source = settings.projects.iter().find(|p| p.directory == directory)
            .or_else(|| {
                let identity = crate::git::project_identity(&directory)?;
                settings.projects.iter().find(|p| crate::git::project_identity(&p.directory).as_ref() == Some(&identity))
            })
            .ok_or("Proyecto no registrado: usá add --path DIRECTORIO")?;
        let mut test = source.test_configs.iter().find(|c| c.id == config)
            .ok_or("Configuración de pruebas no encontrada; agregala en test_configs")?.clone();
        let rebase = |value: &mut String| {
            if let Ok(relative) = Path::new(value).strip_prefix(&source.directory) {
                *value = directory.join(relative).to_string_lossy().into();
            }
        };
        if let Some(value) = &mut test.env_file { rebase(value); }
        if let Some(value) = &mut test.jdk { rebase(value); }
        for value in &mut test.inputs { rebase(value); }
        let mut project = source.clone();
        project.directory = directory;
        project.selected_worktree = None;
        Ok((settings, project, test))
    }
    pub(crate) fn edit<T>(&self, change: impl FnOnce(&mut Settings) -> Result<T>) -> Result<T> {
        let _guard = SettingsLock::acquire(&self.path())?;
        let expected = fs::read(self.path()).map_err(|e| e.to_string())?;
        let mut settings = self.load()?;
        let result = change(&mut settings)?;
        if fs::read(self.path()).map_err(|e| e.to_string())? != expected {
            return Err("projects.json cambió durante la edición; no se reemplazó".into());
        }
        self.save(&settings)?;
        Ok(result)
    }
    pub fn target(
        &self,
        project: &str,
        config: Option<&str>,
        directory: Option<&Path>,
    ) -> Result<(Project, Config)> {
        let (mut p, mut c) = self.find(project, config)?;
        let chosen = directory
            .or(p.selected_worktree.as_deref())
            .unwrap_or(&p.directory);
        let chosen =
            plain(fs::canonicalize(chosen).map_err(|_| "El worktree seleccionado no existe")?);
        if !crate::git::same_project(&p.directory, &chosen) {
            return Err("El directorio no corresponde a este proyecto/worktree".into());
        }
        let rebase = |value: &mut String| {
            if let Ok(relative) = Path::new(value).strip_prefix(&p.directory) {
                *value = chosen.join(relative).to_string_lossy().into();
            }
        };
        if let Some(file) = &mut c.env_file {
            rebase(file);
        }
        if let Some(jdk) = &mut c.jdk {
            rebase(jdk);
        }
        for file in &mut c.config_files {
            rebase(file);
        }
        for file in &mut c.inputs {
            rebase(file);
        }
        if let Some(build) = &mut c.build {
            rebase(&mut build.executable);
            for arg in &mut build.args {
                rebase(arg);
            }
            if let Some(dir) = &mut build.directory {
                rebase(dir);
            }
        }
        match &mut c.run {
            RunSpec::JavaJar { artifact, args, .. } => {
                rebase(artifact);
                for arg in args {
                    rebase(arg);
                }
            }
            RunSpec::Command { executable, args } => {
                rebase(executable);
                for arg in args {
                    rebase(arg);
                }
            }
        }
        p.directory = chosen;
        Ok((p, c))
    }
    pub fn select_worktree(&self, project: &str, directory: &Path) -> Result<()> {
        let _guard = SettingsLock::acquire(&self.path())?;
        let mut settings = self.load()?;
        let p = settings
            .projects
            .iter_mut()
            .find(|p| p.id == project)
            .ok_or("Proyecto no encontrado")?;
        let path = plain(fs::canonicalize(directory).map_err(|_| "El worktree no existe")?);
        if !crate::git::same_project(&p.directory, &path) {
            return Err("Worktree de otro proyecto".into());
        }
        p.selected_worktree = (path != p.directory).then_some(path);
        self.save(&settings)
    }
    pub fn add_directory(&self, path: &Path) -> Result<String> {
        let _guard = SettingsLock::acquire(&self.path())?;
        let dir = plain(fs::canonicalize(path).map_err(|e| e.to_string())?);
        let mut s = self.load()?;
        if let Some(p) = s.projects.iter().find(|p| p.directory == dir) {
            return Ok(p.id.clone());
        }
        let name = dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let base: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let mut id = base.clone();
        let mut n = 2;
        while s.projects.iter().any(|p| p.id == id) {
            id = format!("{base}-{n}");
            n += 1;
        }
        let mut configs = Vec::new();
        if dir.join("pom.xml").exists() {
            let module = if dir.join("application/pom.xml").exists() {
                "application"
            } else {
                ""
            };
            let pom = dir.join(module).join("pom.xml");
            let xml = fs::read_to_string(pom).map_err(|e| e.to_string())?;
            let (artifact, ver) = maven_coordinates(&xml)?;
            let artifact = artifact.unwrap_or(name.clone());
            let ver = ver.unwrap_or_else(|| "0.0.1-SNAPSHOT".into());
            let jar = if module.is_empty() {
                format!("target/{artifact}-{ver}.jar")
            } else {
                format!("{module}/target/{artifact}-{ver}.jar")
            };
            let build = s
                .maven_adapter
                .as_ref()
                .map(|adapter| CommandSpec {
                    executable: "pwsh".into(),
                    args: vec![
                        "-NoProfile".into(),
                        "-File".into(),
                        adapter.clone(),
                        "-ProjectDir".into(),
                        dir.to_string_lossy().into(),
                        "-Module".into(),
                        module.into(),
                    ],
                    directory: None,
                })
                .or_else(|| {
                    let wrapper = dir.join("mvnw.cmd");
                    let mut args = Vec::new();
                    if !module.is_empty() {
                        args.extend(["-pl".into(), module.into(), "-am".into()]);
                    }
                    args.extend(["-T".into(), "1C".into(), "-DskipTests".into(), "package".into()]);
                    Some(CommandSpec {
                        executable: if wrapper.is_file() {
                            wrapper.to_string_lossy().into()
                        } else {
                            "mvn.cmd".into()
                        },
                        args,
                        directory: None,
                    })
                });
            let jdk = std::env::var_os("JAVA_HOME")
                .map(PathBuf::from)
                .filter(|p| p.join("bin/java.exe").is_file());
            configs.push(Config {
                id: "local".into(),
                name: "Local".into(),
                env_file: dir.join(".env").exists().then_some(".env".into()),
                env: BTreeMap::new(),
                jdk: jdk.map(|p| p.to_string_lossy().into()),
                profiles: vec![],
                config_files: vec![],
                build,
                run: RunSpec::JavaJar {
                    artifact: jar,
                    snapshot: false,
                    cds: false,
                    jvm_args: vec![],
                    args: vec![],
                },
                inputs: default_inputs(),
                input_excludes: vec![],
                readiness: None,
            });
            configs.push(JavaPreset::optimized()?.configure(configs[0].clone())?);
        }
        let test_configs = if dir.join("pom.xml").is_file() {
            vec![TestConfig { id: "tests".into(), name: "Tests".into(), env_file: None,
                env: BTreeMap::new(), jdk: configs.first().and_then(|c| c.jdk.clone()),
                inputs: default_inputs(), input_excludes: vec![],
                parallel_safe: None, max_forks: None }]
        } else { vec![] };
        s.projects.push(Project {
            id: id.clone(),
            name,
            directory: dir,
            selected_worktree: None,
            configs,
            test_configs,
        });
        self.save(&s)?;
        Ok(id)
    }
}
pub fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Err("ID inválido: use letras ASCII, números, - o _".into())
    } else {
        Ok(())
    }
}
pub(crate) fn plain(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(v) = s.strip_prefix("\\\\?\\UNC\\") {
        PathBuf::from(format!("\\\\{v}"))
    } else if let Some(v) = s.strip_prefix("\\\\?\\") {
        PathBuf::from(v)
    } else {
        path
    }
}
// Only project/version is inherited. Dependencies and plugins have their own coordinates.
fn maven_coordinates(xml: &str) -> Result<(Option<String>, Option<String>)> {
    use quick_xml::{events::Event, Reader};

    let mut reader = Reader::from_str(xml);
    let mut path = Vec::<String>::new();
    let (mut artifact, mut version, mut inherited) = (String::new(), String::new(), String::new());
    loop {
        let event = reader.read_event().map_err(|_| "POM XML inválido")?;
        let value: &str = match &event {
            Event::Start(tag) => {
                path.push(tag.local_name().as_ref().to_owned());
                continue;
            }
            Event::End(_) => {
                path.pop();
                continue;
            }
            Event::Text(text) => text.as_ref(),
            Event::CData(text) => text.as_ref(),
            Event::DocType(_) => return Err("El POM no admite DTD".into()),
            Event::Eof if path.is_empty() => break,
            Event::Eof => return Err("POM XML incompleto".into()),
            _ => continue,
        };
        match path.as_slice() {
            [root, key] if root == "project" && key == "artifactId" => artifact.push_str(value),
            [root, key] if root == "project" && key == "version" => version.push_str(value),
            [root, parent, key] if root == "project" && parent == "parent" && key == "version" => {
                inherited.push_str(value);
            }
            _ => {}
        }
    }
    let nonempty = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_owned());
    Ok((
        nonempty(&artifact),
        nonempty(&version).or_else(|| nonempty(&inherited)),
    ))
}

#[cfg(test)]
mod maven_tests {
    use super::maven_coordinates;

    #[test]
    fn coordinates_before_parent_and_inherited_version_ignore_dependencies() {
        let pom = r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
            <!-- <artifactId>stale</artifactId> -->
            <artifactId> application </artifactId>
            <parent><artifactId>root</artifactId><version>1.2.3</version></parent>
            <dependencies><dependency>
                <artifactId>commons</artifactId><version>9.9.9</version>
            </dependency></dependencies>
        </project>"#;
        assert_eq!(
            maven_coordinates(pom).unwrap(),
            (Some("application".into()), Some("1.2.3".into()))
        );
    }

    #[test]
    fn dependency_version_does_not_mask_parent_version() {
        let pom = r#"<project>
            <parent><artifactId>root</artifactId><version>1</version></parent>
            <artifactId>service</artifactId>
            <dependencies><dependency><version>2</version></dependency></dependencies>
        </project>"#;
        assert_eq!(
            maven_coordinates(pom).unwrap(),
            (Some("service".into()), Some("1".into()))
        );
    }

    #[test]
    fn explicit_version_wins_regardless_of_order() {
        let pom = r#"<project>
            <parent><version>1</version></parent>
            <build><plugins><plugin><artifactId>plugin</artifactId><version>2</version></plugin></plugins></build>
            <artifactId>service</artifactId><version> 3-SNAPSHOT </version>
        </project>"#;
        assert_eq!(
            maven_coordinates(pom).unwrap(),
            (Some("service".into()), Some("3-SNAPSHOT".into()))
        );
    }

    #[test]
    fn nested_values_do_not_replace_missing_coordinates() {
        let pom = "<project><parent><artifactId>root</artifactId></parent><properties><version>4</version></properties></project>";
        assert_eq!(maven_coordinates(pom).unwrap(), (None, None));
    }

    #[test]
    fn malformed_pom_is_rejected() {
        assert!(maven_coordinates("<project><version>2</project>").is_err());
        assert!(maven_coordinates("<project><artifactId>service").is_err());
        assert!(maven_coordinates("<!DOCTYPE project><project/>").is_err());
    }
}

pub fn resolve(p: &Project, path: &str) -> PathBuf {
    let v = PathBuf::from(path);
    if v.is_absolute() {
        v
    } else {
        p.directory.join(v)
    }
}
pub fn environment(p: &Project, c: &Config) -> Result<BTreeMap<String, String>> {
    let mut env: BTreeMap<String, String> = std::env::vars()
        .map(|(k, v)| (k.to_ascii_uppercase(), v))
        .collect();
    if let Some(file) = &c.env_file {
        let path = resolve(p, file);
        let entries = dotenvy::from_path_iter(&path)
            .map_err(|_| format!("No se puede leer .env: {}", path.display()))?;
        for entry in entries {
            let (k, v) = entry.map_err(|_| "Sintaxis inválida en .env (contenido omitido)")?;
            env.insert(k.to_ascii_uppercase(), v);
        }
    }
    env.extend(
        c.env
            .iter()
            .map(|(k, v)| (k.to_ascii_uppercase(), v.clone())),
    );
    if let Some(jdk) = &c.jdk {
        let path = resolve(p, jdk);
        if !path.join("bin/java.exe").is_file() {
            return Err("El JDK configurado no contiene bin/java.exe".into());
        }
        env.insert("JAVA_HOME".into(), path.to_string_lossy().into());
        let existing = env
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        env.retain(|k, _| !k.eq_ignore_ascii_case("PATH"));
        env.insert(
            "PATH".into(),
            format!("{};{}", path.join("bin").display(), existing),
        );
    }
    if !c.profiles.is_empty() {
        env.insert("SPRING_PROFILES_ACTIVE".into(), c.profiles.join(","));
    }
    if !c.config_files.is_empty() {
        let files: Vec<String> = c
            .config_files
            .iter()
            .map(|f| {
                format!(
                    "file:{}",
                    resolve(p, f).to_string_lossy().replace('\\', "/")
                )
            })
            .collect();
        env.insert("SPRING_CONFIG_ADDITIONAL_LOCATION".into(), files.join(","));
    }
    env.remove("CODEX_HEAVY_GATE_ACTIVE");
    Ok(env)
}
pub fn branch(dir: &Path) -> String {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("git")
        .args(["-C", &dir.to_string_lossy(), "branch", "--show-current"])
        .creation_flags(0x08000000)
        .output();
    if let Ok(o) = out {
        if o.status.success() {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            return if s.is_empty() {
                "HEAD detached".into()
            } else {
                s
            };
        }
    }
    "Sin Git / no disponible".into()
}

// A job fingerprints the checkout three times. Resolve both names with one Git
// process, preserving the newline previously hashed from "rev-parse HEAD".
fn revision(dir: &Path) -> (String, Option<String>) {
    use std::os::windows::process::CommandExt;
    if let Ok(out) = std::process::Command::new("git")
        .arg("-C").arg(dir)
        .args(["rev-parse", "HEAD", "--symbolic-full-name", "HEAD"])
        .creation_flags(0x08000000)
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some((sha, reference)) = text.split_once('\n') {
                let name = match reference.trim() {
                    "HEAD" => "HEAD detached".into(),
                    name => name.strip_prefix("refs/heads/").map(str::to_owned)
                        .unwrap_or_else(|| branch(dir)),
                };
                return (name, Some(format!("{sha}\n")));
            }
        }
    }
    // A repository without a first commit still has a branch name.
    (branch(dir), None)
}
pub(crate) fn ignored(path: &Path, c: &Config, root: &Path) -> bool {
    ignored_relative(path.strip_prefix(root).unwrap_or(path), &c.input_excludes)
}
pub(crate) fn ignored_relative(path: &Path, excludes: &[String]) -> bool {
    if !excludes.is_empty() {
        let rel = path.to_string_lossy().replace('\\', "/");
        if excludes
            .iter()
            .any(|x| rel == *x || rel.starts_with(&format!("{x}/")))
        {
            return true;
        }
    }
    path.file_name()
        .map(|n| {
            matches!(
                n.to_string_lossy().as_ref(),
                ".git"
                    | ".idea"
                    | ".vscode"
                    | "target"
                    | "node_modules"
                    | ".next"
                    | "dist"
                    | "build"
                    | "out"
                    | "output"
                    | "logs"
                    | ".gradle"
                    | ".local"
                    | ".diagnostics"
                    | ".reviews"
                    | ".codex-worktrees"
                    | ".worktrees"
            )
        })
        .unwrap_or(false)
}
pub(crate) enum ScanError {
    InitialLookup(PathBuf, std::io::Error),
    ObservedEntry(std::io::Error),
}
impl ScanError {
    pub(crate) fn explain(self, was_present: impl FnOnce(&Path) -> bool) -> String {
        let (observed, error) = match self {
            Self::InitialLookup(path, error) => (was_present(&path), error),
            Self::ObservedEntry(error) => (true, error),
        };
        if observed && matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) {
            format!("invalidated: desapareció una entrada durante la enumeración: {error}")
        } else { error.to_string() }
    }
}
pub(crate) type ScanResult = std::result::Result<(Vec<PathBuf>, bool), ScanError>;
fn walk(path: &Path, metadata: Option<fs::Metadata>, c: &Config, root: &Path, files: &mut Vec<PathBuf>, cacheable: &mut bool) -> std::result::Result<(), ScanError> {
    use std::os::windows::fs::MetadataExt;
    let meta = match metadata {
        Some(meta) => meta,
        None => fs::symlink_metadata(path).map_err(|error| ScanError::InitialLookup(path.to_owned(), error))?,
    };
    if meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0 { *cacheable = false; }
    let kind = meta.file_type();
    if kind.is_symlink() {
        return Err(ScanError::ObservedEntry(std::io::Error::other(format!("Entrada symlink no soportada: {}", path.display()))));
    }
    if kind.is_dir() {
        for item in fs::read_dir(path).map_err(ScanError::ObservedEntry)? {
            let item = item.map_err(ScanError::ObservedEntry)?;
            let child = item.path();
            if !ignored(&child, c, root) {
                walk(&child, Some(item.metadata().map_err(ScanError::ObservedEntry)?), c, root, files, cacheable)?;
            }
        }
    } else if kind.is_file() {
        files.push(path.to_path_buf());
    }
    Ok(())
}
pub fn hash_file(path: &Path) -> Result<String> {
    let mut h = Sha256::new();
    feed_file(path, &mut h, &mut [0; 65536]).map_err(|e| e.to_string())?;
    Ok(format!("{:x}", h.finalize()))
}
fn feed_file(path: &Path, h: &mut Sha256, buffer: &mut [u8]) -> std::io::Result<u64> {
    let mut f = fs::File::open(path)?;
    let mut bytes = 0;
    loop {
        let n = f.read(buffer)?;
        if n == 0 {
            break;
        }
        h.update(&buffer[..n]);
        bytes += n as u64;
    }
    Ok(bytes)
}
pub fn fingerprint(p: &Project, c: &Config, env: &BTreeMap<String, String>) -> Result<String> {
    fingerprint_observed(p, c, env, None, &input_roots(p,c), &[]).map(|(key, ..)| key)
}
pub(crate) fn input_roots(p: &Project, c: &Config) -> Vec<PathBuf> {
    c.inputs.iter().map(|s| resolve(p,s)).filter(|path| !ignored(path,c,&p.directory)).collect()
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct FingerprintTimings {
    #[serde(default)]
    pub inventory_hit: bool,
    pub scan_ms: u64,
    pub git_ms: u64,
    pub hash_ms: u64,
    pub files: usize,
    pub bytes: u64,
}
pub(crate) fn fingerprint_observed(p: &Project, c: &Config, env: &BTreeMap<String, String>, inventory: Option<&crate::inventory::Inventory>, roots: &[PathBuf], previous_roots: &[PathBuf]) -> Result<(String, FingerprintTimings, String, Option<String>)> {
    let clock = std::time::Instant::now();
    let scan = || {
        let mut files = Vec::new();
        let mut cacheable = true;
        for root in roots {
            walk(root, None, c, &p.directory, &mut files, &mut cacheable)?;
        }
        files.sort();
        files.dedup();
        Ok((files, cacheable))
    };
    let mut files = match inventory {
        Some(index) => index.files(p, c, previous_roots, scan)?,
        None => crate::inventory::Selection::uncached(scan().map_err(|e| e.explain(|path| previous_roots.iter().any(|root| root == path)))?.0),
    };
    let mut observed = FingerprintTimings { inventory_hit: files.hit, scan_ms: clock.elapsed().as_millis() as u64, files: files.names.len(), ..Default::default() };
    let mut h = Sha256::new();
    h.update(p.directory.to_string_lossy().as_bytes());
    let mut build_config = c.clone();
    build_config.readiness = None;
    h.update(serde_json::to_vec(&build_config).unwrap());
    // Build tools may interpolate any environment value. Persist only the digest.
    h.update(serde_json::to_vec(env).unwrap());
    let prefix = h;
    for attempt in 0..2 {
        let mut h = prefix.clone();
        let clock = std::time::Instant::now();
        let (branch, raw_head) = revision(&p.directory);
        h.update(&branch);
        let head = raw_head.map(|raw| {
            h.update(&raw);
            raw.trim().to_owned()
        });
        observed.git_ms += clock.elapsed().as_millis() as u64;
        let clock = std::time::Instant::now();
        let mut buffer = [0u8; 65536];
        for path in files.names.iter() {
            h.update(
                path.strip_prefix(&p.directory)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .as_bytes(),
            );
            h.update([0]);
            observed.bytes += feed_file(path, &mut h, &mut buffer).map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound || files.changed() {
                    format!("invalidated: cambió una entrada durante la lectura: {error}")
                } else { error.to_string() }
            })?;
            h.update([0]);
        }
        observed.hash_ms += clock.elapsed().as_millis() as u64;
        if !files.changed() {
            return Ok((format!("{:x}", h.finalize()), observed, branch, head));
        }
        if let Some(index) = inventory.filter(|_| attempt == 0) {
            let clock = std::time::Instant::now();
            let fresh = index.scan(p, c, roots, scan)?;
            observed.scan_ms += clock.elapsed().as_millis() as u64;
            if fresh.names == files.names && fresh.observed() {
                files = fresh;
                continue;
            }
        }
        break;
    }
    Err("invalidated: las entradas cambiaron durante la verificación".into())
}

pub const DEFAULT_MAVEN_OPTS: &str =
    "-XX:+TieredCompilation -XX:TieredStopAtLevel=1 -Xms64m -Xmx512m";

pub fn ensure_fast_maven_opts(env: &mut BTreeMap<String, String>) {
    let already_set = env
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("MAVEN_OPTS") && !v.trim().is_empty());
    if !already_set {
        env.insert("MAVEN_OPTS".into(), DEFAULT_MAVEN_OPTS.into());
    }
}

pub fn jdk_major_version(jdk_dir: &Path) -> Option<u32> {
    let text = fs::read_to_string(jdk_dir.join("release")).ok()?;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("JAVA_VERSION=") else {
            continue;
        };
        let value = rest.trim().trim_matches('"');
        let major = value.split(['.', '-', '+', '_']).next()?;
        return major.parse::<u32>().ok();
    }
    None
}

pub fn find_executable(name: &str, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() {
        return path.is_file().then(|| path.to_path_buf());
    }
    let path_value = env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| v.as_str())?;
    for dir in std::env::split_paths(path_value) {
        for candidate in [
            name.to_owned(),
            format!("{name}.exe"),
            format!("{name}.cmd"),
        ] {
            let full = dir.join(candidate);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

#[cfg(test)]
mod runtime_perf_tests {
    use super::*;

    #[test]
    fn ensure_fast_maven_opts_preserves_existing_value() {
        let mut env = BTreeMap::new();
        ensure_fast_maven_opts(&mut env);
        assert_eq!(env.get("MAVEN_OPTS").map(String::as_str), Some(DEFAULT_MAVEN_OPTS));

        let mut custom = BTreeMap::from([("maven_opts".into(), "-Xmx2g".into())]);
        ensure_fast_maven_opts(&mut custom);
        assert_eq!(custom.get("maven_opts").map(String::as_str), Some("-Xmx2g"));
        assert!(!custom.contains_key("MAVEN_OPTS"));
    }

    #[test]
    fn optimized_preset_enables_cds_and_fast_startup_flags() {
        let preset = JavaPreset::optimized().unwrap();
        let base = Config {
            id: "local".into(),
            name: "Local".into(),
            env_file: None,
            env: BTreeMap::new(),
            jdk: None,
            profiles: vec![],
            config_files: vec![],
            build: None,
            run: RunSpec::JavaJar {
                artifact: "app.jar".into(),
                snapshot: false,
                cds: false,
                jvm_args: vec!["-Xmx2g".into()],
                args: vec![],
            },
            inputs: default_inputs(),
            input_excludes: vec![],
            readiness: None,
        };
        let configured = preset.configure(base).unwrap();
        let RunSpec::JavaJar { cds, jvm_args, .. } = configured.run else {
            panic!("expected JavaJar");
        };
        assert!(cds);
        assert!(jvm_args.iter().any(|a| a == "-XX:TieredStopAtLevel=1"));
        assert!(jvm_args.iter().any(|a| a == "-XX:+UseStringDeduplication"));
        assert!(!jvm_args.iter().any(|a| a == "-Xmx2g"));
    }
}
