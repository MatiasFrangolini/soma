# Soma

Runner nativo para **Windows x64** pensado para compilar, ejecutar y testear aplicaciones Java/Maven de la forma más rápida y liviana posible, desde una ventana nativa o una CLI con respuestas JSON.

GUI y CLI comparten un único dueño y una cola de trabajos Maven para reutilizar resultados y coordinar terminales y agentes sin duplicar builds ni saturar la máquina.

Podés mantener varios backends abiertos en **proyectos o worktrees distintos**. Soma asigna puertos libres a las aplicaciones Spring Boot y muestra el consumo de RAM por ejecución. La capacidad disponible de la PC determina cuántas podés iniciar. Para reducir la memoria de cada JVM, probá el [perfil compacto](docs/portability.md).

## Instalar

Con [Scoop](https://scoop.sh):

```powershell
scoop bucket add soma https://github.com/MatiasFrangolini/soma
scoop install soma/soma
```

También podés descargar el ZIP de la [última versión](https://github.com/MatiasFrangolini/soma/releases/latest) y extraerlo manteniendo `Soma.exe` y `soma-cli.exe` juntos.

Para proyectos Java necesitás un JDK compatible y Maven (o el Wrapper del repositorio). Git habilita la selección de ramas y worktrees. `mvnd` (Maven Daemon) es opcional.

## Velocidad y bajo consumo en Java

- **JVM optimizada para desarrollo:** los proyectos Maven nuevos crean dos perfiles: **Local** (defaults de la JVM) y **JVM optimizada** (`G1GC`, C1-only `TieredStopAtLevel=1`, `ReservedCodeCacheSize=96m`, `UseStringDeduplication`, `SoftRefLRUPolicyMSPerMB=100`, heap `64–768 MiB` y **Auto-CDS** `cds: true` en JDK 19+ para acelerar el arranque y reducir RAM).
- **Builds y Maven livianos por defecto:** Soma inyecta `MAVEN_OPTS` C1-only (`64–512 MiB`) cuando el entorno no define uno propio, ajusta la concurrencia de trabajos y los hilos de Maven según CPU y RAM libres y habilita `-DreuseForks=true` en tests. Si instalás `mvnd`, podés activarlo con `"maven_daemon": true` en `projects.json`.
- **Autorregulación nativa en tests:** cada job corre en un Win32 Job Object con prioridad `BelowNormal` (usa toda la CPU libre sin trabar el escritorio) y calcula su presupuesto `T × forks ≤ S` al admitirse según RAM libre, reserva (`3584 MiB` por defecto) y el pico histórico medido por proyecto (JVM + contenedores Testcontainers).

Para aplicar el preset optimizado a un proyecto ya registrado:

```powershell
soma-cli projects
soma-cli apply-preset --project ID --preset jvm-optimized
```

Los flags están en [presets/jvm-optimized.json](presets/jvm-optimized.json).

## Usar la ventana

1. Abrí **Soma** desde Inicio o ejecutá `soma`.
2. Elegí **Carpeta** y seleccioná tu proyecto. Si tiene `pom.xml`, Soma prepara las configuraciones Java.
3. Revisá **Abrir config** (JDK, JAR, `.env` y build) y elegí **Compilar y Run**.
4. **Run build vigente** reutiliza el último build cuando el checkout y sus entradas no cambiaron. **Worktree** y **Rama** permiten cambiar dónde ejecutar.
5. Para abrir otro backend, elegí **Nueva ejecución** y otro checkout. Volvé a cualquier ejecución desde el selector para ver sus logs o detenerla con **Stop**. Cerrar la ventana detiene todas las ejecuciones de esa instancia.

## Usar la CLI

```powershell
soma-cli add --path C:\repos\mi-app
soma-cli run --path C:\repos\mi-app --config jvm-optimized
soma-cli run --path C:\repos\mi-app-otra-rama --config jvm-optimized
soma-cli status
soma-cli wait --operation ID --ready
soma-cli status --operation ID --health
soma-cli logs --operation ID --tail 100
soma-cli stop --operation ID
```

El segundo `run` requiere un worktree existente. Guardá el `operation_id` que devuelve cada arranque. Consultá `status` para identificar el checkout y su puerto en `operations`. La guía de [ejecuciones simultáneas](CLI.md#ejecuciones-simultáneas) detalla puertos, memoria y servicios compartidos.

La CLI trabaja **sin abrir ventanas** y reutiliza el dueño del directorio de datos o inicia uno temporal que se cierra al quedar ocioso. `soma-cli show` abre la ventana del mismo proceso. Usá `--after CURSOR` en `logs` para leer solo lo nuevo sin repetir historial.

## Compilar y probar con Maven

```powershell
soma-cli jobs doctor --path C:\repos\mi-app --config tests
soma-cli jobs submit --path C:\repos\mi-app --config tests --kind test -- test
soma-cli jobs wait --job ID --summary
soma-cli jobs logs --job ID --tail 100
soma-cli jobs cancel --job ID
```

- **Deduplicación y cancelación:** pedidos equivalentes comparten el trabajo con `participant_id` independientes. Retirate con `jobs release --job ID --participant ID` o cancelá directamente con `jobs cancel --job ID` (`--force` si hay otros participantes activos).
- **Control por proyecto:** configurá `parallel_safe` y `max_forks` en `test_configs`, o pasá `--serial` en `jobs submit` para suites que requieren 1 hilo y 1 fork.
- **Veredictos confiables:** `jobs wait --summary` valida código de salida, evidencia Surefire/Failsafe y finalización real de Maven; un proceso terminado anormalmente o sin `BUILD SUCCESS` queda `interrupted`, nunca `passed`.

## Configuración y actualizaciones

Tus datos y logs viven en `%USERPROFILE%\.soma` (precedencia: proceso dueño → `.env` → overrides explícitos). Usá `soma-cli config-path` y `soma-cli validate` para editar y comprobar `projects.json`. Reservá `--data-dir` para entornos aislados.

Para actualizar, cerrá tus ejecuciones y ejecutá:

```powershell
soma-update
```

Para desinstalar: `scoop uninstall soma` (conserva tus datos personales).

## Más información

- [Referencia completa de CLI y configuración](CLI.md) (`soma-cli help`).
- [Portabilidad, requisitos Java y compilación](docs/portability.md) (`PORTABILITY.md` en el ZIP).
- [Publicar una versión](docs/releases.md).
- [Licencia MIT](LICENSE).
