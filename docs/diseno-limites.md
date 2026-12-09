# Diseño: límites de recursos y trabajos pesados en ccfarm (fase 1)

Estado: borrador para revisar. No hay nada implementado.

## 1. Punto de partida (equipo antiguo, medido el 9-12-2026)

- 30 GB de RAM visibles, 8 núcleos. En uso 19 GB; disponibles 11 GB.
- zram de 15 GB (zstd) con 10 GB de datos comprimidos en 2,4 GB, y un swapfile de 16 GB casi sin usar.
- cgroups v2. El gestor de usuario (`user@1000.service`) ya delega `cpu memory pids`; `io` no.
- `systemd-oomd` está activo con la configuración por defecto; `earlyoom` no está.
- Docker usa el driver `systemd` de cgroups (Docker con root).
- Presión de memoria (PSI): `full avg60` ≈ 1,9 %. Hay momentos en que todo el equipo espera a la memoria.

Reparto aproximado de la memoria por programa:

| Programa | Memoria |
|---|---|
| Chrome | 6,9 GB |
| Claude Code (las ~25 sesiones despiertas) | 6,6 GB |
| Firefox (procesos «Isolated») | 4,0 GB |
| Claude Desktop | 1,7 GB |
| php-fpm 8.5 | 1,2 GB |
| Ferdium | 0,9 GB |
| node, dockerd, tmux, gnome-shell… | ~1,5 GB |

Conclusión: los navegadores y las apps de escritorio pesan tanto como todas las sesiones juntas. Los picos que congelan el equipo vienen de lo que lanzan las sesiones: compilaciones, OCR, pruebas E2E y stacks Docker. Hay que limitar eso y reservar un margen fijo para el escritorio.

## 2. Objetivos

1. El escritorio no se congela nunca, haga lo que haga una sesión.
2. Una sesión que se desboca se frena o muere ella sola, no otra ni el escritorio.
3. Nunca hay dos trabajos pesados peleándose por la memoria del mismo equipo.
4. Lo que se queda encendido sin uso se apaga pronto.
5. La misma configuración vale para los dos equipos, cada uno con sus cifras.

## 3. Estructura de cgroups

```
user@1000.service
├── session.slice          ← escritorio, navegadores, terminales (sin tocar)
└── ccfarm.slice           ← todas las sesiones de ccfarm, con tope común
    ├── ccfarm-<ventana>.scope        ← una por sesión: claude + sus shells + lo que lance
    │   └── (procesos de la sesión)
    └── ccfarm-heavy-<id>.scope       ← un trabajo pesado, con su propio tope

system.slice
└── ccfarm-docker.slice    ← todos los contenedores de desarrollo, con tope común
```

### 3.1 Una unidad por sesión

- `keepalive_command` (src/main.rs) se envuelve en
  `systemd-run --user --scope --slice=ccfarm.slice --unit=ccfarm-<ventana> -p MemoryHigh=… -p MemoryMax=… -p CPUWeight=…`.
- Todo lo que lance la sesión queda dentro, incluidos los procesos que se desenganchan con `nohup` o `setsid`. Un proceso no sale de su cgroup por quedarse huérfano.
- Efecto extra: la vigilancia de restos puede saber exactamente de qué sesión es cada proceso leyendo `/proc/<pid>/cgroup`, sin las heurísticas actuales de rutas y nombres.
- Las sesiones ya despiertas entran en su unidad en el siguiente reinicio o despertar. No se mueven procesos en caliente.

### 3.2 Trabajos pesados

- `ccfarm run --heavy [--mem 8G] -- <comando>` lanza el comando en su propio `ccfarm-heavy-<id>.scope` dentro de `ccfarm.slice`, con:
  - `MemoryMax` propio (por defecto 6 GB en el antiguo y 8 GB en el nuevo);
  - `CPUWeight=20`, para que ceda la CPU al escritorio y a las sesiones interactivas;
  - `nice 10` e `ionice -c3` (el controlador `io` no está delegado, así que la prioridad de disco va por `ionice`);
  - `MAKEFLAGS=-j<n>` con un n razonable para ese equipo, para que `make -j8` no se lance a ciegas.
- Plazas: cada equipo tiene un número fijo de plazas pesadas (1 en el antiguo y 2 en el nuevo, para empezar). Se reservan con `flock` sobre ficheros en `~/.local/state/ccfarm/slots/`.
- Si no hay plaza, el comando espera en cola, avisa de que está esperando y arranca en cuanto se libera una. No falla ni se lanza igualmente.
- Admisión: aunque haya plaza, si la memoria disponible del equipo está por debajo del `--mem` pedido, también espera.
- Cuando haya dos equipos (fase 2), un trabajo pesado podrá ir al otro equipo si allí hay plaza. En la fase 1 solo se usa la plaza local.

### 3.3 Docker

Los contenedores cuelgan de `dockerd` (Docker con root), no de la sesión, así que no entran en el cgroup de la sesión. Propuesta:

- `"cgroup-parent": "ccfarm-docker.slice"` en `/etc/docker/daemon.json`, más un drop-in de systemd con `MemoryHigh` y `MemoryMax` para esa slice. Todos los contenedores quedan bajo un tope común. Necesita sudo una vez y reiniciar Docker.
- Límites por contenedor en los `compose.yml` de cada proyecto (`mem_limit`, `cpus`). Se lo pediría a cada sesión para su stack.
- La atribución a la sesión sigue siendo por la etiqueta `com.docker.compose.project.working_dir` y por los montajes, como ahora.

## 4. Cifras propuestas

Son puntos de partida; la fase de medición (sección 9) puede cambiarlas.

| | antero (32 GB, 8 hilos) | Radbodo (40 GB, Ryzen 7 250: 8 núcleos / 16 hilos) |
|---|---|---|
| Reserva para escritorio (fuera de ccfarm) | ~12 GB | ~12 GB + lo que use la gráfica (GTT) |
| `ccfarm.slice` MemoryHigh / MemoryMax | 14 GB / 16 GB | 18 GB / 21 GB |
| `ccfarm-docker.slice` MemoryHigh / MemoryMax | 4 GB / 5 GB | 6 GB / 7 GB |
| Sesión: MemoryHigh / MemoryMax | 2,5 GB / 4 GB | 3 GB / 5 GB |
| Trabajo pesado: MemoryMax por defecto | 6 GB | 8 GB |
| Plazas pesadas | 1 | 2 |
| `ccfarm.slice` CPUQuota | 700 % (deja 1 hilo) | 1400 % (deja 2 hilos, un núcleo físico) |
| `MAKEFLAGS` en trabajos pesados | `-j4` | `-j8` (uno por núcleo físico) |

Notas:

- La suma de los topes por sesión supera el tope de la slice a propósito: casi todas las sesiones están quietas casi siempre. El tope de la slice es lo que protege el escritorio.
- `MemoryHigh` no mata: cuando se supera, el núcleo recupera memoria de esa unidad con prioridad y la ralentiza. `MemoryMax` es el tope duro; si se pasa, el OOM mata dentro de esa unidad.
- Cada sesión puede tener límites propios en `sessions.toml` (por ejemplo, gnomint o desdetucarnet con más memoria).
- zram se mantiene. La reserva del escritorio cuenta con él.

## 5. Presión de memoria: qué hace mem-watch

mem-watch lee `/proc/pressure/memory` y `memory.pressure` de `ccfarm.slice` cada pocos segundos y actúa por escalones:

1. **Presión moderada** (`some avg60` > 10 %): suspende antes de tiempo la sesión inactiva que lleve más tiempo sin uso, aunque no haya llegado a su hora. Una por ronda.
2. **Presión alta** (`full avg10` > 5 %): congela los trabajos pesados con el freezer de cgroups (`systemctl --user freeze ccfarm-heavy-<id>.scope`) y los descongela cuando baja. No se pierde nada; solo se pausan.
3. **Presión crítica:** lo resuelve `systemd-oomd` (sección 6).

Cada acción queda en el log y se avisa a la sesión afectada y en el escritorio.

## 6. systemd-oomd

- `ManagedOOMMemoryPressure=kill` con `ManagedOOMMemoryPressureLimit=60%` en `ccfarm.slice` y en `ccfarm-docker.slice`. Si la presión dentro de la slice se mantiene, oomd mata la unidad hija que más memoria esté recuperando, que casi siempre será un trabajo pesado o una sesión desbocada, nunca el escritorio.
- `session.slice` se queda como está.
- A verificar en la implementación: que oomd actúa sobre unidades del gestor de usuario con esta versión de systemd. Si no, el plan B es `earlyoom` con una lista de procesos preferidos para matar.

## 7. Menos cosas encendidas sin uso

- Vigilancia de restos: un contenedor de desarrollo sin CPU ni red durante 2 horas se avisa a su sesión. Ahora mismo se avisa a partir de días. Los contenedores marcados con `ccfarm keep` quedan fuera.
- Se mantiene el aviso actual a las sesiones para que paren lo que no usan. Con la sección 3.1, la atribución pasa a ser exacta.

## 8. Cambios en ccfarm

- `sessions.toml`: bloque global `[limits]` con las cifras de la sección 4 y campos por sesión (`memory_high`, `memory_max`, `cpu_weight`).
- `keepalive_command`: envoltura con `systemd-run --user --scope`. Si `systemd-run` no está disponible, arranca sin límites y lo avisa.
- Nueva orden `ccfarm run --heavy`: plazas con `flock`, cola, admisión por memoria, scope propio.
- Nueva orden `ccfarm top`: memoria y CPU por sesión leyendo `memory.current` y `cpu.stat` de cada scope, más la presión del equipo.
- mem-watch: escalones de presión (sección 5) y freezer.
- Vigilancia de restos: atribución por cgroup.
- Nueva orden `ccfarm setup-limits`: crea la slice y los drop-ins de usuario e imprime las órdenes con sudo para Docker y oomd, sin ejecutarlas.
- README: documentar todo lo anterior.
- Mensaje a todas las sesiones: usar `ccfarm run --heavy` para compilaciones, OCR y pruebas E2E, y poner `mem_limit` a sus stacks Docker.

## 9. Pruebas (TDD)

Unitarias:

- Lectura de `[limits]` y de los límites por sesión, con valores por defecto.
- Construcción de los argumentos de `systemd-run` y nombres de unidad saneados.
- Lectura de PSI (`/proc/pressure/memory` y `memory.pressure`).
- Función de decisión de mem-watch: dada una presión y unas sesiones, qué acción toca.
- Plazas: reserva, cola por orden de llegada y liberación cuando el proceso muere, con directorios temporales.

Integración, contra systemd real en scopes de prueba con límites pequeños:

- Un proceso que reserva memoria sin parar dentro de un scope con `MemoryMax=64M` muere él solo y su scope desaparece, sin afectar a otro scope hermano.
- Dos `ccfarm run --heavy` con 1 plaza: el segundo espera y arranca cuando el primero acaba.
- Freeze y thaw de un scope con un proceso `sleep`: queda congelado (`cgroup.events` frozen 1) y vuelve.
- Un proceso lanzado con `setsid` desde una sesión sigue dentro de su scope.

No se puede probar automáticamente: el comportamiento real de oomd bajo presión del equipo entero. Se comprobará a mano con un estrés controlado.

## 10. Despliegue por pasos

1. Solo medir, un día: `ccfarm top` en modo lectura para ver consumos reales por sesión y ajustar las cifras.
2. Unidades por sesión con límites generosos en 2 o 3 sesiones; comprobar que nada se rompe.
3. Todas las sesiones, con las cifras de la sección 4.
4. Docker en su slice (necesita sudo y reiniciar Docker).
5. Plazas pesadas y aviso a las sesiones.
6. Escalones de presión y oomd.
7. Equipo nuevo: la misma configuración con sus cifras.

## 11. Preguntas abiertas

- Equipo nuevo: Radbodo, AMD Ryzen 7 250 (8 núcleos / 16 hilos) con Radeon 780M integrada. También tendrá navegadores abiertos, así que su reserva de escritorio es como la de antero más la memoria compartida de la gráfica.
- La Radeon 780M de Radbodo tiene 512 MiB reservados en exclusiva (VRAM, unos 433 MiB en uso) y puede tomar de la RAM normal hasta unos 18,6 GiB más (GTT) cuando lo necesita; ahora usa 1,3 GiB y lo devuelve al acabar. Consecuencias:
  - Esa memoria la piden los procesos que usan la gráfica (navegadores, escritorio) y, hasta donde sé, el controlador `memory` de cgroups no la cuenta: no entra en los topes de `ccfarm.slice` ni en los de cada sesión. Sí aparece en la presión de memoria del equipo (PSI), así que mem-watch y oomd la ven indirectamente. A verificar en la implementación.
  - `ccfarm top` y mem-watch leerán `mem_info_gtt_used` de `/sys/class/drm/card*/device/` para mostrarla y tenerla en cuenta: la reserva del escritorio en Radbodo se calcula como fija + GTT en uso.
  - Si en la práctica crece mucho (por ejemplo, por pestañas con WebGL o vídeo), se puede limitar el máximo con el parámetro del núcleo `ttm.pages_limit` (o `amdgpu.gttsize`), por ejemplo a 4 u 8 GiB. No lo propongo de entrada: con 1,3 GiB en uso no hace falta, y no ejecutas modelos de IA en local.
- ¿php-fpm 8.5 (1,2 GB) es de algún proyecto que podría ir en Docker o apagarse cuando no se usa?
- ¿Tamaño de zram en el nuevo? Propongo el mismo esquema: zram con zstd del 50 % de la RAM y swapfile de reserva.
