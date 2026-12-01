# 🎮 Piles! — Juego de Cartas Multijugador

Juego de cartas multijugador en tiempo real donde los jugadores compiten para completar 6 sets de 4 prendas idénticas. Backend en Rust (Axum + WebSockets); frontend en TypeScript estricto (el menú en la mesa dibujado con PixiJS) empaquetado con esbuild en `client/dist/piles.js` y servido por el mismo binario.

## 🚀 Características

- ✅ Multijugador en tiempo real (2–8 jugadores) vía WebSockets
- ✅ Quick Time Events (QTE) para resolver conflictos de intercambio
- ✅ Sistema de lobbies
- ⏳ Puntuación persistente con PostgreSQL — diferido, ver `TODO.md`

No hay base de datos: el servidor no tiene ninguna dependencia externa y las salas y partidas viven en memoria. Lo único en disco es el Elo (`ratings.json`, en el directorio de trabajo) y las grabaciones (`recordings/`). Los resultados de quien vincula su cuenta van además a Session Manager.

## 📋 Requisitos previos

- **Rust** (stable) con Cargo
- **[nushell](https://www.nushell.sh/)** — la consola de este proyecto en local
- Navegador web moderno

Los bloques marcados `nu` se ejecutan en tu máquina. Los marcados `bash` se
ejecutan en el VPS, cuya consola es bash (ver `DEPLOY.md`).

## 🛠️ Correr en local

El binario sirve el frontend estático desde `./client` **relativo al directorio de trabajo**, así que hay que lanzarlo desde la raíz del repo, no desde `server/`:

```nu
cd d:/2026-projects/piles-game
cargo run --manifest-path server/Cargo.toml
```

Servidor, WebSocket (`/ws`) y frontend quedan todos en `http://localhost:3000` — abre directamente `http://localhost:3000/`. No hace falta un servidor HTTP aparte para el cliente. (Las herramientas de `tools/` esperan el servidor local en el puerto 3077: ver `tools/README.md`.)

Tras cambiar algo de `client/`: `pnpm check` y `pnpm build` en `tools/`, y commit de `client/dist/` (la CI falla si no coincide con la fuente).

(`PORT` es configurable por variable de entorno; por defecto `3000`.)

## 🎯 Endpoints

- `GET /health` — health check
- `GET /api/qr/:lobby_code/matriz` — el QR de invitación de la sala como matriz (el menú lo forma con cartas)
- `GET /api/recordings` (`?n=`) — lista las partidas grabadas
- `GET /api/recordings/:file` — devuelve una grabación (la usa `replay.html`)
- `GET /api/estado` — resumen público de lo que hay en marcha (versión, conexiones, salas)
- `GET /api/elo/:key` — el Elo de una clave, con su Top 3
- `POST /api/elo/link` — pasar el Elo de un navegador a una cuenta de Session Manager
- `GET /ws` — WebSocket del juego (lobbies, intercambios, QTE, verificación)
- todo lo demás — estático, servido desde `client/`

Las grabaciones tienen ruta propia a propósito: viven fuera de `client/`, así que
`ServeDir` no las alcanza y hay que servirlas a mano.

## 📁 Estructura del proyecto

```
piles-game/
├── server/              # Backend Rust (Axum)
│   ├── src/
│   │   ├── main.rs      # Entry point, rutas, sirve client/ como estático
│   │   ├── websocket.rs # Conexión, lobby, QTE y verificación — el 60% del backend
│   │   ├── bot.rs       # Jugador artificial que rellena huecos en la sala
│   │   ├── record.rs    # Vuelca cada partida a recordings/*.jsonl
│   │   ├── ratings.rs  elo.rs   # Elo (ratings.json) y su cálculo
│   │   ├── chat.rs  taunts.rs   # Chat de la sala de espera (y limpieza de apodos); burlas
│   │   ├── debug.rs     # /api/estado, versión, notas del cliente
│   │   └── game/        # deck.rs, models.rs, lobby.rs, messages.rs
│   └── Cargo.toml
├── client/                     # Frontend estático (lo sirve el propio binario)
│   ├── index.html              # La página: menú y partida; carga dist/piles.js
│   ├── lobby.html              # Solo redirige los enlaces viejos a /
│   ├── lobby.css               # Estilos base de la partida
│   ├── gestos.ts  gestos.css   # Botones que se deslizan para confirmar
│   ├── juego/                  # La lógica en módulos ES, por dominio: red, sala, tablero,
│   │                           #   toques, pelea…; index.ts es la entrada. TypeScript
│   │                           #   estricto: `pnpm check` en tools/ (la CI también)
│   ├── globales.d.ts  tsconfig.json  # Tipos de i18n.js y agapornis-ui; config de tsc
│   ├── mesa/  partida/         # El menú en la mesa y el estilo de la partida
│   ├── tipos/                  # Tipos TS de los mensajes, generados de messages.rs (ts-rs) al
│   │                           #   pasar `cargo test`; no se editan, la CI comprueba que estén al día
│   ├── dist/piles.js           # Todo lo anterior junto (esbuild). No se edita: `pnpm build`
│   │                           #   en tools/ y commit; la CI falla si no coincide con la fuente
│   ├── i18n.js                 # Idiomas (es, en, zh): diccionarios y t(); ver tools/README.md
│   ├── replay.html             # Reproduce una grabación de recordings/
│   ├── musica/                 # Las pistas .ogg (ver musica/README.md)
│   ├── agapornis-ui/           # Diales de Elo, rangos y avisos (vendorizado)
│   ├── sw.js  manifest.webmanifest  # PWA (instalable; el service worker es red primero)
│   ├── cards.webp              # Hoja de sprites: 50 prendas × 4 colores + reverso
│   └── qr-scanner*.min.js      # qr-scanner 1.4.2 (nimiq, MIT), vendorizado
├── recordings/                 # Partidas grabadas (.jsonl), servidas por /api/recordings
├── tools/                      # `pnpm build` del cliente y pruebas: ver tools/README.md
├── diseno/                     # Fuentes de los sprites (Blender) y notas del menú en la mesa
├── musica/                     # La música en LMMS (.mmp) y su flujo (`nu tools/musica.nu`)
├── .env.example
├── DEPLOY.md                   # Entornos (producción/beta) y cómo desplegar
├── LANZAMIENTO.md              # Qué falta para abrirlo a desconocidos
└── TODO.md                     # Backlog real y priorizado — léelo antes que este README
```

## 🧪 Testing

```nu
cd server
cargo test
```

Smoke test manual:
```nu
http get http://localhost:3000/health   # → OK
```

## 🐛 Troubleshooting

- **404 en `/` o cualquier estático**: casi siempre significa que lanzaste el binario desde `server/` en vez de la raíz del repo — `ServeDir::new("client")` resuelve relativo al cwd.
- **El servidor no inicia**: verifica que el puerto 3000 esté disponible.
- **Error de compilación de Rust**: `rustup update`, luego `cargo clean` y `cargo build`. En nu cada línea corre solo si la anterior fue bien, así que basta con ponerlas seguidas.

## 📝 Backlog

Ver `TODO.md` — tiene el estado real: qué falta probar con jugadores de verdad, qué mecánicas están a medias y qué bugs se conocen (entre ellos, sin anti-cheat en las peleas).

## 🚢 Deploy

VPS compartido con artchat y gamesessions (agapornis), con pm2 + nginx.
Este proyecto no usa Docker.

Hay **dos entornos aislados**, con procesos, puertos y checkouts distintos:

| | dominio | rama | puerto |
|---|---|---|---|
| producción | `piles.agapornis.app` | `master` | 3000 |
| beta | `beta.piles.agapornis.app` | `beta` | 3010 |

Los cambios van **siempre a beta primero**; solo se promueven a `master` una
vez probados ahí. La beta no se conecta con Session Manager: no hace falta
cuenta y las partidas de prueba no cuentan en perfiles reales.

Procedimiento completo, y las dos reglas de la máquina (compilar con `nice`
y `-j 1` porque no hay swap; `sudo` pide contraseña) en `DEPLOY.md`.

## 👥 Autores

- Desarrollado con Claude Code

---

🎮 ¡Diviértete jugando Piles!
