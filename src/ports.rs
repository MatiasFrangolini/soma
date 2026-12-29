use crate::{
    model::{CommandSpec, Config, Result, RunSpec},
    readiness::Readiness,
};
use std::{
    collections::BTreeMap,
    io::Read,
    net::{Ipv4Addr, Ipv6Addr, TcpListener},
};
use windows_sys::Win32::{Foundation::*, System::Threading::CreateMutexW};

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(crate) enum Policy {
    #[default]
    Default,
    Auto,
    Configured,
    Exact(u16),
}

impl Policy {
    pub(crate) fn parse(value: Option<&str>) -> Result<Self> {
        match value {
            None => Ok(Self::Default),
            Some("auto") => Ok(Self::Auto),
            Some("fixed") => Ok(Self::Configured),
            Some(s) => s
                .parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .map(Self::Exact)
                .ok_or_else(|| "Usá --port auto, fixed o un puerto entre 1 y 65535".into()),
        }
    }
}

// A name, not thread ownership: unlike a checkout lease it must also exclude
// other Soma launches while the JVM hasn't opened its own socket yet.
pub(crate) struct Lease {
    pub port: u16,
    handle: HANDLE,
}

impl Drop for Lease {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

impl Lease {
    fn reserve(port: u16) -> Option<Self> {
        let name = crate::wide(&format!("Local\\SomaPort-{port}"));
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return None;
        }
        let lease = Self { port, handle };
        (unsafe { GetLastError() } != ERROR_ALREADY_EXISTS).then_some(lease)
    }

    fn try_port(port: u16) -> Option<Self> {
        // A peer may already own the port and be about to bind its JVM.
        // Take the name before even probing a known port.
        let lease = if port == 0 {
            let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
            Self::reserve(socket.local_addr().ok()?.port())?
        } else {
            let lease = Self::reserve(port)?;
            drop(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok()?);
            lease
        };
        // Windows can accept a wildcard bind while a specific address already
        // has a listener (and vice versa). Probe the actual loopback as well.
        let port = lease.port;
        drop(TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).ok()?);
        for address in [Ipv6Addr::LOCALHOST, Ipv6Addr::UNSPECIFIED] {
            if let Err(error) = TcpListener::bind((address, port)) {
                // IPv6 may be disabled. A real collision on either family matters.
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                ) {
                    return None;
                }
            }
        }
        Some(lease)
    }

    fn acquire(policy: Policy, preferred: u16, management: Option<u16>) -> Result<Self> {
        let available = |port| Self::try_port(port).filter(|lease| Some(lease.port) != management);
        if let Policy::Exact(port) = policy {
            return available(port).ok_or_else(|| format!("port_busy: el puerto {port} no está disponible"));
        }
        available(preferred)
            .or_else(|| (0..16).find_map(|_| available(0)))
            .ok_or_else(|| "port_busy: Windows no pudo asignar un puerto libre".into())
    }
}

fn server_arg(arg: &str) -> Option<&str> {
    arg.strip_prefix("--server.port=")
        .or_else(|| arg.strip_prefix("-Dserver.port="))
}

fn spring_boot_jar(command: &CommandSpec) -> bool {
    // The Spring Boot Maven plugin writes the loader entries before the
    // application and its dependencies. ZIP entry names are uncompressed.
    const LOADER: &[u8] = b"org/springframework/boot/loader/";
    let Some(pair) = command.args.windows(2).find(|pair| pair[0] == "-jar") else {
        return false;
    };
    let Ok(jar) = std::fs::File::open(&pair[1]) else {
        return false;
    };
    let mut header = Vec::new();
    jar.take(64 * 1024).read_to_end(&mut header).is_ok()
        && header.windows(LOADER.len()).any(|name| name == LOADER)
}

// Called only for the runtime, after the build stamp has been checked. Neither
// the build environment nor the profile on disk receives a transient port.
pub(crate) fn assign(
    policy: Policy,
    previous: Option<u16>,
    config: &Config,
    command: &mut CommandSpec,
    env: &mut BTreeMap<String, String>,
    readiness: &mut Option<Readiness>,
) -> Result<Option<Lease>> {
    let health_port = readiness
        .as_ref()
        .map(|r| r.target().map(|t| t.port))
        .transpose()?;
    let argument = command.args.iter().rev().find_map(|a| server_arg(a));
    let server = argument.or_else(|| env.get("SERVER_PORT").map(String::as_str));
    let management = command
        .args
        .iter()
        .rev()
        .find_map(|arg| {
            arg.strip_prefix("--management.server.port=")
                .or_else(|| arg.strip_prefix("-Dmanagement.server.port="))
        })
        .or_else(|| env.get("MANAGEMENT_SERVER_PORT").map(String::as_str))
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|port| *port > 0);
    let spring = server.is_some()
        || management.is_some()
        || env.contains_key("SPRING_PROFILES_ACTIVE")
        || readiness.as_ref().is_some_and(|r| r.url.contains("/actuator/"));
    let configured = server
        .or_else(|| env.get("PORT").map(String::as_str))
        .and_then(|s| s.parse::<u16>().ok());
    if policy == Policy::Configured
        || (policy == Policy::Default
            && (!matches!(config.run, RunSpec::JavaJar { .. })
                || (!spring && configured.is_none() && !spring_boot_jar(command))
                || configured == Some(0)))
    {
        return Ok(None);
    }
    let separate = management.filter(|port| Some(*port) != configured);
    let http_health = health_port.filter(|port| Some(*port) != separate);
    let preferred = previous.or(configured).or(http_health).unwrap_or(8080);
    let lease = Lease::acquire(policy, preferred, separate)?;
    let port = lease.port.to_string();
    if let Some(spec) = readiness {
        // A separately configured management endpoint is not the HTTP port.
        if http_health.is_some() && (configured.is_none() || configured == http_health) {
            spec.set_port(lease.port)?;
        }
    }
    for arg in &mut command.args {
        if server_arg(arg).is_some() {
            arg.truncate(arg.find('=').unwrap() + 1);
            arg.push_str(&port);
        }
    }
    env.insert("PORT".into(), port.clone());
    env.insert("SERVER_PORT".into(), port);
    Ok(Some(lease))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_unbound_reservation_excludes_peers_and_updates_spring_arguments_and_health() {
        let held = Lease::acquire(Policy::Auto, 0, None).unwrap();
        let port = held.port;
        let app: Config = serde_json::from_value(json!({
            "id":"app","name":"App","run":{"kind":"java_jar","artifact":"app.jar"}
        }))
        .unwrap();
        let mut command = CommandSpec {
            executable: "java".into(),
            directory: None,
            args: vec![
                format!("-Dserver.port={port}"),
                "-jar".into(),
                "app.jar".into(),
                format!("--server.port={port}"),
            ],
        };
        let mut env = BTreeMap::new();
        let mut health = Some(
            serde_json::from_value(json!({
                "url":format!("https://[::1]:{port}/actuator/health?full=1")
            }))
            .unwrap(),
        );
        assert!(assign(
            Policy::Configured,
            None,
            &app,
            &mut command,
            &mut env,
            &mut health
        )
        .unwrap()
        .is_none());
        assert!(env.is_empty());
        assert!(assign(
            Policy::Exact(port),
            None,
            &app,
            &mut command,
            &mut env,
            &mut health
        )
        .is_err());
        let other = assign(Policy::Default, None, &app, &mut command, &mut env, &mut health)
            .unwrap()
            .unwrap();
        let next = other.port;
        assert_ne!(next, port);
        assert_eq!(env["SERVER_PORT"], next.to_string());
        assert_eq!(env["PORT"], next.to_string());
        assert_eq!(command.args[0], format!("-Dserver.port={next}"));
        assert_eq!(command.args[3], format!("--server.port={next}"));
        assert_eq!(
            health.unwrap().url,
            format!("https://[::1]:{next}/actuator/health?full=1")
        );
        drop(held);
        assert!(Lease::acquire(Policy::Exact(port), 0, None).is_ok());
    }

    #[test]
    fn explicit_actuator_port_is_never_used_as_the_implicit_http_port() {
        let app: Config = serde_json::from_value(json!({
            "id":"app","name":"App","run":{"kind":"java_jar","artifact":"app.jar"}
        }))
        .unwrap();
        for source in ["env", "-Dmanagement.server.port=", "--management.server.port="] {
            let (management, pinned) = {
                let first = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                let second = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                (
                    first.local_addr().unwrap().port(),
                    second.local_addr().unwrap().port(),
                )
            };
            let url = format!("http://127.0.0.1:{management}/actuator/health");
            let mut env = BTreeMap::new();
            let mut cmd = CommandSpec {
                executable: "java".into(),
                directory: None,
                args: vec![],
            };
            if source == "env" {
                env.insert("MANAGEMENT_SERVER_PORT".into(), management.to_string());
            } else {
                cmd.args.push(format!("{source}{management}"));
            }
            for policy in [Policy::Default, Policy::Exact(pinned)] {
                let mut health = Some(serde_json::from_value(json!({"url":url})).unwrap());
                let mut environment = env.clone();
                let lease = assign(policy, None, &app, &mut cmd, &mut environment, &mut health)
                    .unwrap()
                    .unwrap();
                assert_ne!(lease.port, management);
                assert_eq!(health.unwrap().url, url);
                assert_eq!(environment["SERVER_PORT"], lease.port.to_string());
            }
        }
    }

    #[test]
    fn generic_commands_opt_in_and_keep_an_independent_management_endpoint() {
        let app: Config = serde_json::from_value(json!({
            "id":"app","name":"App","run":{"kind":"command","executable":"app.exe"}
        }))
        .unwrap();
        let mut cmd = CommandSpec {
            executable: "app.exe".into(),
            directory: None,
            args: Vec::new(),
        };
        let mut env = BTreeMap::from([("PORT".into(), "0".into())]);
        let mut health = Some(serde_json::from_value(json!({"url":"http://localhost:9090/health"})).unwrap());
        assert!(
            assign(Policy::Default, None, &app, &mut cmd, &mut env, &mut health)
                .unwrap()
                .is_none()
        );
        assert_eq!(env["PORT"], "0");
        let lease = assign(Policy::Auto, None, &app, &mut cmd, &mut env, &mut health)
            .unwrap()
            .unwrap();
        assert_eq!(env["PORT"], lease.port.to_string());
        assert_eq!(health.unwrap().url, "http://localhost:9090/health");
    }
}
