# Diseño: repartir las sesiones entre antero y Radbodo

Estado: borrador para revisar. No hay nada implementado. El diseño de límites (`diseno-limites.md`) queda como complemento de menor prioridad.

## 1. Situación

| | antero | Radbodo |
|---|---|---|
| IP | 192.168.3.7 | 192.168.3.205 |
| CPU | 8 hilos | Ryzen 7 250, 8 núcleos / 16 hilos |
| RAM | 32 GB (30 visibles) + zram | 40 GB (37 visibles) |
| Uso | escritorio con navegadores, todas las sesiones | escritorio con navegadores, ninguna sesión |
| Software | tmux, Docker, Claude Code, ccfarm | aún no tiene tmux, Docker, Claude Code ni ccfarm |

- Los dos están siempre encendidos, en la misma red con cable, y se usan a la vez con Deskflow y clipboardwire.
- Mismo usuario (uid 1000). SSH sin contraseña en los dos sentidos.

## 2. Objetivo

Que la carga se reparta sola entre los dos equipos, sin que David tenga que pensar en qué equipo está cada sesión:

1. Desde cualquiera de los dos equipos, cualquier orden de ccfarm funciona con cualquier sesión.
2. Las sesiones despiertan en el equipo que tiene margen.
3. Una sesión se puede mover de equipo con una orden y conserva su conversación.
4. Lo que no puede moverse se queda fijo donde debe.

## 3. Ideas de fondo

- **Las sesiones se mueven solo cuando están suspendidas.** Mover una sesión que trabaja (procesos, contenedores, puertos) es frágil y no compensa. Como mem-watch ya suspende y despierta sesiones continuamente, despertar en el otro equipo es el momento natural para repartir.
- **Cada sesión vive entera en un equipo:** su Claude, su carpeta, sus shells y sus contenedores. Nada de carpetas compartidas por red: git, Docker, `node_modules` y la vigilancia de cambios de ficheros van mal sobre NFS o sshfs.
- **Moverse cuesta poco con cable:** rsync solo copia lo que cambió desde la última vez, y la segunda mudanza de un proyecto es casi instantánea.

## 4. Arquitectura

### 4.1 Una granja, dos equipos

`sessions.toml` gana una lista de equipos y, por sesión, preferencias de ubicación:

```toml
[[host]]
name = "antero"
address = "192.168.3.7"

[[host]]
name = "radbodo"
address = "192.168.3.205"

[[session]]
path = "~/proyectos/gnomint"
name = "gnomint"
prefer = "radbodo"        # trabajos pesados: preferirlo, sin obligar

[[session]]
path = "~/proyectos/clipboardwire"
name = "clipboardwire"
pin = "antero"            # no se mueve nunca
```

- La ubicación actual de cada sesión no va en `sessions.toml` (cambia sola), sino en un fichero de estado: `~/.local/state/ccfarm/placement.toml`.
- `sessions.toml` y `placement.toml` viven en antero y se copian a Radbodo cada vez que cambian. Una sola fuente de verdad, para que los dos equipos no discrepen.

### 4.2 Órdenes que van al equipo correcto

- Cada equipo tiene su propio tmux `cc` y su ccfarm, con las ventanas y pestañas de sus sesiones en su escritorio.
- Si la sesión no está en este equipo, la orden se reenvía tal cual: `ssh radbodo ccfarm send "X" "..."`. Funciona igual para `send`, `restore`, `suspend`, `restart`, `keep` y `leftovers`.
- `ccfarm send` sigue siendo la forma en que las sesiones se hablan entre sí, estén donde estén. El texto que reciben no cambia.
- `ccfarm list` junta los dos equipos y añade la columna EQUIPO, con la memoria y la carga de cada uno al final.
- `ccfarm open "X"` abre la sesión en la pantalla donde se ejecuta la orden. Si la sesión corre en el otro equipo, la abre con `ssh -t otro tmux attach`.
- mem-watch corre en los dos equipos, cada uno vigilando lo suyo. Las decisiones de reparto (sección 6) las toma solo el de antero, para que no haya dos coordinadores.

### 4.3 Mover una sesión: `ccfarm move "X" radbodo`

1. Suspende la sesión si está despierta. Si está ocupada, no la mueve, igual que `suspend`.
2. Para sus contenedores Docker (`docker compose stop`) y comprueba que no le quedan procesos (cgroup o vigilancia de restos).
3. Copia con rsync al otro equipo:
   - la carpeta del proyecto, con `.git` y todo;
   - su conversación y su memoria: `~/.claude/projects/<carpeta codificada>/`;
   - sus marcas de estado de ccfarm.
4. Deja en el equipo de origen una marca `.ccfarm-moved` en la carpeta del proyecto, para que nadie trabaje en esa copia por error. La copia no se borra: así, la vuelta es casi instantánea.
5. Anota la nueva ubicación en `placement.toml`.
6. La reanuda en el otro equipo con `--resume`, con toda su conversación.

Los volúmenes de Docker (bases de datos de desarrollo) no se copian por defecto: o se regeneran con las semillas del proyecto, o se copian con `--with-volumes` (exporta el volumen y lo importa al otro lado por SSH).

Antes de mover, `move` comprueba si hay cosas fuera de la carpeta del proyecto que dependen de ella y que se quedarían en el equipo de origen, y avisa:

- líneas del crontab que usan esa carpeta (hoy hay 9 líneas, que tocan davefxespacio, desdetucarnet, EmausAPP y healthymummy);
- tareas programadas de Claude (`~/.claude/scheduled-tasks/`, 30 tareas: Cuéntamo, Habeas, laudanza, Emaús…);
- servicios de usuario de systemd que apuntan a la carpeta;
- túneles SSH o procesos marcados con `ccfarm keep`.

Por defecto, esas cosas se quedan en el equipo de origen y siguen funcionando, porque la carpeta sigue ahí. Si la tarea escribe en el proyecto, `move` lo avisa y no mueve la sesión sin `--force`.

## 5. Qué hay que preparar en Radbodo (fase 0)

- Instalar tmux, Docker, rsync (ya está) y Claude Code; iniciar sesión en Claude Code con la misma cuenta.
- Compilar o copiar ccfarm y el servicio de mem-watch.
- Copiar la configuración global de Claude: `~/.claude/CLAUDE.md`, `~/.claude/settings.json`, las skills, `~/.claude/davefx-writing-style.md` y la configuración de MCP de `~/.claude.json`. Propongo sincronizarla desde antero con una orden `ccfarm sync-config`, no a mano.
- Credenciales: claves SSH de los servidores, GPG, `gh auth`, `~/.gitconfig`, y los `.env` (estos viajan dentro de cada carpeta de proyecto).
- Chrome con la extensión Claude in Chrome y las sesiones iniciadas en los sitios que usan las sesiones que se muevan a Radbodo. Claude in Chrome permite elegir entre varios navegadores conectados; queda por comprobar si una sesión de Radbodo puede usar el Chrome de antero.

## 6. El reparto automático

### 6.1 Al despertar

Cuando una sesión suspendida despierta (orden de David, mensaje de otra sesión, tarea programada), ccfarm elige el equipo:

1. Si tiene `pin`, va a ese equipo.
2. Si no, puntúa los dos equipos:
   - memoria disponible menos la reserva del escritorio;
   - presión de memoria (PSI) y carga de CPU de los últimos minutos;
   - trabajos pesados en marcha.
3. **Se queda donde estaba** salvo que el otro equipo tenga claramente más margen (por ejemplo, 4 GB más disponibles o la mitad de presión). Así no se mueve por diferencias pequeñas.
4. `prefer` suma puntos a su equipo preferido.
5. Si el ganador no es el equipo donde estaba, hace la mudanza (4.3) antes de reanudarla. Con cable, lo normal son unos segundos.

### 6.2 Con un equipo saturado

mem-watch de antero mira los dos equipos cada minuto. Si uno está bajo presión sostenida (más de 5 minutos) y el otro tiene margen:

- elige en el equipo saturado la sesión **inactiva** que más ocupa y que pueda moverse;
- la suspende y la reanuda en el otro equipo;
- una por ronda y con un mínimo de 10 minutos entre mudanzas, para no rebotar sesiones.

Al principio funcionaría en **modo propuesta**: avisa en el escritorio y en el log («antero está saturado; movería Cuéntamo a Radbodo»), y solo mueve si David lo confirma con `ccfarm move`. Cuando la propuesta acierte de forma habitual, se pasa a modo automático con `[balance] mode = "auto"`.

### 6.3 Sesiones nuevas

Una sesión nueva sin `pin` ni `prefer` empieza en el equipo con más margen; si están parejos, en Radbodo.

## 7. Reparto inicial propuesto

En Radbodo (`prefer = "radbodo"`), las que lanzan trabajos pesados o stacks Docker:

- gnomint (compilaciones de GnuTLS y su contenedor);
- desdetucarnet (OCR);
- Cuéntamo, Cuéntamo + Habeas (stack Docker y E2E nocturna);
- Emaús - App, laudanza, Hermaily, San Dámaso, Factutronic, Wareferry (stacks de desarrollo y pruebas);
- THM Global (túnel a Jenkins y E2E).

En antero (`pin`), solo lo que dependa de ese escritorio o de ese hardware. El conserje (sesión «ccfarm») se queda en antero de momento, por decisión de David. Fija en antero: clipboardwire. Ninguna otra: David prefiere que todo se reparta.

El resto, sin preferencia: el reparto automático las coloca.

Hay que revisar antes de mover cada una: el crontab y las tareas programadas que dependan de ella (4.3).

## 8. Órdenes nuevas

- `ccfarm move <sesión> <equipo> [--with-volumes] [--force]`
- `ccfarm where [sesión]`: en qué equipo está cada sesión.
- `ccfarm balance [--dry-run]`: qué movería ahora el reparto y por qué.
- `ccfarm sync-config`: copia la configuración global de Claude y de ccfarm a Radbodo.
- `ccfarm list`: añade la columna EQUIPO.

## 9. Pruebas (TDD)

Unitarias:

- Lectura de `[[host]]`, `pin` y `prefer`, y de `placement.toml`.
- Enrutado: dada una sesión y su ubicación, la orden se ejecuta en local o se reenvía por SSH con los argumentos bien escapados.
- Puntuación y decisión de reparto: con margen parecido se queda; con mucha diferencia se mueve; `pin` manda; `prefer` suma; no hay rebote dentro de los 10 minutos.
- Construcción de las órdenes de rsync, con rutas codificadas como las de `~/.claude/projects`.
- Detección de dependencias fuera de la carpeta (crontab, tareas programadas, servicios) a partir de ficheros de ejemplo.

Integración:

- Dos «equipos» simulados en la misma máquina, con `ssh localhost` y directorios de estado distintos: `send` y `restore` reenviados funcionan.
- Mudanza real de una sesión de prueba con un proyecto de juguete y una conversación inventada: la conversación llega, `--resume` la encuentra y la copia del origen queda marcada.
- Mudanza de ida y vuelta: la segunda copia solo transfiere lo cambiado.

A mano: la primera mudanza real entre antero y Radbodo, con una sesión poco importante.

## 10. Por pasos

1. **Preparar Radbodo** (sección 5).
2. **Equipos y enrutado:** `[[host]]`, `placement.toml`, órdenes reenviadas y `list` con EQUIPO. Todas las sesiones siguen en antero.
3. **`ccfarm move`** y primera mudanza manual de una sesión poco importante.
4. **Mover a mano las sesiones pesadas** del reparto inicial (sección 7).
5. **Reparto al despertar** (6.1).
6. **Propuestas con un equipo saturado** (6.2) y, cuando acierten, modo automático.

Con los pasos 1 a 4 la carga de antero ya baja mucho; los pasos 5 y 6 la mantienen repartida sin intervención.

## 11. Tareas programadas

- La app de escritorio de Claude está instalada en los dos equipos. Hoy las 30 tareas programadas (`~/.claude/scheduled-tasks/`) solo existen en antero; Radbodo no tiene ninguna.
- Regla: cada tarea programada existe en un único equipo. `ccfarm sync-config` no copia `~/.claude/scheduled-tasks/` ni el crontab, para que nunca se dupliquen.
- Una tarea programada que trabaja en la carpeta de un proyecto se ejecuta en el equipo donde está esa carpeta «viva». Mientras la sesión del proyecto esté en Radbodo, la tarea de antero trabajaría sobre la copia marcada como movida: `move` lo detecta (4.3) y propone llevar la tarea con la sesión. Esto se decide sesión por sesión, al moverla.

