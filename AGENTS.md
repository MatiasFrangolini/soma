# Soma

Runner nativo para Windows en Rust enfocado en compilar, ejecutar y testear aplicaciones Java/Maven de la forma más rápida y liviana posible. GUI y CLI comparten un único dueño mediante IPC local y respuestas JSON.

## Operación y propiedad

- **Dueño compartido:** usá `%USERPROFILE%\.soma` para compartir instancia y cola; reservá `--data-dir` / `SOMA_HOME` para aislamiento. La CLI inicia dueños temporales sin ventana y los retira al vaciarse la cola; `show` mantiene abierta la ventana hasta cierre explícito.
- **Propiedad estricta:** guardá tu `operation_id` o `job_id` + `participant_id`. Detené solo tu ejecución con `stop --operation ID`, retirá tu participación con `jobs release --job ID --participant ID`, o cancelá un trabajo con `jobs cancel --job ID` (`--force` si hay múltiples participantes activos).
- **Backends simultáneos.** Revisá `status.operations` por checkout, configuración y commit. Arrancá con `run --path DIRECTORIO` y consultá `wait --operation ID --ready` para conocer el puerto asignado en `status.port`. Usá el ID para salud, logs, reinicio y parada. `close` afecta a todo el dueño.
- **Evidencia vs. estado vivo:** los resultados y logs en disco sobreviven al cierre del dueño; comprobá salud actual con `status --operation ID --health` y validación final con `jobs wait --job ID --summary` (un `status` con `ok:true` solo confirma la consulta).
- **Espera y diagnóstico:** ejecutá `jobs wait --summary` en una sesión no bloqueante del anfitrión; continuá logs incrementales con `--after CURSOR` dentro del mismo alcance (un `cursor_expired` exige una lectura nueva).
- **IPC desde sandbox Windows:** todo comando IPC (incluidos `status` y `logs`) escribe al named pipe del dueño. Ante `access_denied`/`os_error:5` por token de integridad baja, ejecutá el comando exacto con el mecanismo autorizado del anfitrión y verificá el JSON.

## Arquitectura del repositorio

- `model.rs`: configuración (`projects.json`), precedencia de entorno (sistema → `.env` → overrides), `DEFAULT_MAVEN_OPTS`, detección de JDK/`mvnd` y vigencia de builds.
- `owner.rs`: autoridad única y ciclo de vida temporal/interactivo.
- `applications.rs` y `ports.rs` administran las ejecuciones por checkout, la admisión por memoria y la reserva de puertos locales.
- `engine.rs`: operaciones, Auto-CDS (JDK 19+), Win32 Job Object con prioridad `BelowNormal` y detección de `JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS`, logs rotativos.
- `daemons.rs`: daemons `mvnd` libres; cada uno vive en el Job Object de los trabajos que lo usan, así cancelar o cerrar el dueño termina todo el árbol.
- `resources.rs`: RAM/CPU del host, cálculo de presupuesto `T × forks ≤ S` y muestreo de memoria Testcontainers (`docker_shared` cuando hay concurrencia).
- `jobs.rs`, `jobs_cli.rs`, `job_output.rs`, `job_history.rs`: cola, deduplicación, `cancel`/`release`, guardia de `BUILD SUCCESS`, veredictos y archivo acotado.
- `reports.rs`: evidencia Surefire/Failsafe XML; `observation.rs`: cursores y atribución; `test_profiles.rs`: `doctor` y `config-clone`; `worker.rs`: consola/Ctrl+C; `ipc.rs`: protocolo; `ui.rs`: controles Win32.
- **Invariantes:** conservá las colas acotadas, el control de reentrada del visor UI y las entradas ajenas al editar `projects.json` (ejecutá `soma-cli validate` después). `snapshot:true` aísla el JAR autocontenido. Verificá aparte las bases, los proveedores y los puertos adicionales que use cada aplicación.

## Validación local

- **Unitarios (secuencial por fixtures de disco):** `WINDRES=windres.exe cargo test -- --test-threads=1` (cubre XML adverso, presupuesto `T × forks`, `MAVEN_OPTS`, preset JVM, CLI y cursores).
- **E2E relevantes:** `tests/self-regulation.ps1` (autorregulación, `BelowNormal`, `cancel`, cierres anormales), `tests/job-output.ps1` (veredictos, archivo, `doctor`, `config-clone`), `tests/cli-arguments.ps1`, `tests/jobs.ps1`, `tests/concurrency.ps1`, `tests/daemon.ps1` (reutilización y cierre de `mvnd`), `tests/verify.ps1`, `tests/targets.ps1`, `tests/applications.ps1` (seis aplicaciones, puertos y controles independientes) y `tests/distribution.ps1`.

## Referencias (cargar según tarea)

- **Comandos, flags, filtros, cursores, veredictos y autorregulación (`parallel_safe`, `max_forks`, `--serial`, `job_ram_reserve_mb`, `maven_daemon`):** [CLI.md](CLI.md) y `soma-cli help`.
- **Vocabulario de dominio:** [GLOSSARY.md](GLOSSARY.md).
- **Presets JVM, portabilidad y compilación desde clon:** [docs/portability.md](docs/portability.md) (`PORTABILITY.md` en el ZIP).
- **Publicar versión, lista explícita del bundle y coincidencia `Cargo.toml`/`Cargo.lock`/tag:** [docs/releases.md](docs/releases.md).
