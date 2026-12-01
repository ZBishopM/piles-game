use axum::{
    extract::{ws::{Message, WebSocket, WebSocketUpgrade}, State},
    response::Response,
};
use futures::{sink::SinkExt, stream::StreamExt};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, RwLock};
use tokio::time::{sleep, Duration};
use uuid::Uuid;

use crate::game::{
    LobbyManager, ClientMessage, ServerMessage, Fail, PlayerInfo, LobbyInfo, CardInfo,
    LobbyStatus, PlayerProgress, Card, RankingEntry, STUN_DURATION, set_to_info, CardMove,
    COMBO_WINDOW, COMBO_BASE_X100, COMBO_GAIN_FIGHT_WON_X100, COMBO_GAIN_SET_DONE_X100,
    FRENZY_STUN,
    get_clothing_name,
};
use crate::game::lobby::{Voto, CountdownChange, COUNTDOWN, DEBT_DEADLINE, GRACE_PERIOD, GRACE_SOLO, VOTE_PERIOD};

/// Tipo para enviar mensajes a un cliente específico
type ClientSender = mpsc::UnboundedSender<ServerMessage>;

/// Alguien ha ido a por una carta del centro y estamos dentro de la ventana
/// en la que otro puede ir a por la misma.
#[derive(Debug, Clone)]
pub struct TakeIntent {
    /// `pub(crate)` para que un bot pueda ver que alguien va a por una carta y
    /// decidir si se la pelea. Es el mismo camino que usan dos personas.
    pub(crate) player_id: Uuid,
    nickname: String,
    timestamp: Instant,
}

/// Participante en una pelea. Dónde va la carta lo dice su propio
/// `owed_slot`, así que aquí no hace falta nada más.
#[derive(Debug, Clone)]
struct QtePlayerData {
    player_id: Uuid,
    nickname: String,
}

/// Ventana para considerar que dos jugadores van a por la misma carta.
const CONFLICT_WINDOW: Duration = Duration::from_millis(300);

/// Pelea tardía: hasta cuánto después de que otro la cogiera se pelea por ella.
/// Es el seguro del cliente para dar una jugada por perdida (PENDING_MAX_MS, 2,5 s)
/// y un poco más: pasado eso la petición es vieja, no un toque de alguien que
/// aún la veía.
const VISTA_MAX: Duration = Duration::from_millis(3000);

/// ¿Pudo ver quien pide la carta que otro ya se la había llevado?
///
/// No: el cliente quita la carta del centro en cuanto sabe que otro la cogió,
/// así que si la toca es que en SU pantalla seguía libre. Al principio se medía
/// con su ping (rtt + 80 ms), pero los pings que dice el cliente se quedan cortos
/// y salían «robos»: los dos la habían visto suya y uno la perdía sin pelear.
/// El usuario lo pidió claro: si los dos la tocaron libre, pelea. Siempre.
///
/// Los bots no tienen pantalla: ven el estado al momento, y para ellos la ventana
/// es solo lo que tarda su jugada en llegar (80 ms); si no, cada carta que un bot
/// pide tarde acabaría en pelea.
fn no_pudo_verlo(es_bot: bool, desde: Duration) -> bool {
    desde < if es_bot { Duration::from_millis(80) } else { VISTA_MAX }
}

/// Cada cuánto se mira si una conexión lleva demasiado callada.
const IDLE_CHECK: Duration = Duration::from_secs(5);
/// Cuánto silencio se aguanta EN PARTIDA antes de dar la conexión por caída.
/// Ver el bucle de `handle_socket` para de dónde sale el número.
const IDLE_IN_GAME: Duration = Duration::from_secs(20);

/// Estado compartido de la aplicación
#[derive(Clone)]
pub struct AppState {
    pub lobby_manager: Arc<LobbyManager>,
    /// Mapa de player_id -> sender para broadcast
    pub connections: Arc<RwLock<HashMap<Uuid, ClientSender>>>,
    /// Intentos de coger carta: lobby_id -> card_id -> TakeIntent
    pub take_intents: Arc<RwLock<HashMap<String, HashMap<u32, TakeIntent>>>>,
    /// Grabador de partidas. Siempre activo: es la función, no una opción.
    pub rec: Arc<crate::record::Recorder>,
    /// El Elo de todos. Ver `ratings.rs`.
    pub ratings: Arc<crate::ratings::Ratings>,
    /// Partidas que se están grabando ahora mismo: lobby -> estado.
    pub grabando: Arc<RwLock<HashMap<String, RecState>>>,
    /// Cuándo se oyó por última vez a cada conexión. Candado normal y no
    /// `RwLock` de tokio: se toca en cada mensaje, nunca a través de un await.
    pub last_seen: Arc<std::sync::Mutex<HashMap<Uuid, Instant>>>,
    /// Jugadores cuyo tablero no cuadraba con el del servidor en la última
    /// muestra: el desajuste solo se da por bueno si se repite (ver
    /// `check_desync`).
    pub desync_seen: Arc<std::sync::Mutex<HashMap<Uuid, DesyncSeen>>>,
    /// Cuándo escribió por última vez cada conexión en el chat, para el límite
    /// de ritmo (`chat::MIN_GAP`). Candado normal: nunca se sostiene a través de
    /// un await.
    pub chat_last: Arc<std::sync::Mutex<HashMap<Uuid, Instant>>>,
    /// Salas con un reloj que manda la mano de todos a quien mira (uno por
    /// sala). Ver `spawn_spectator_feed`.
    pub feeds: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Desde cuándo corre el servidor. Para `/api/estado`.
    pub started: Instant,
    /// Quién cogió qué carta hace un momento, para la burla de quien llega tarde.
    pub recent_takes: Arc<std::sync::Mutex<crate::taunts::Recent>>,
    /// El último ping (ida y vuelta, ms) que mandó cada conexión. Solo para el log
    /// de la pelea tardía (la decisión ya no lo usa).
    pub rtts: Arc<std::sync::Mutex<HashMap<Uuid, u32>>>,
}

/// Un desajuste visto una vez, a la espera de volver a verse.
pub struct DesyncSeen {
    diff: crate::debug::StateDiff,
    at: Instant,
    reported: bool,
}

/// Lo que hace falta saber de una partida mientras se graba.
pub struct RecState {
    /// Fichero al que va.
    pub file: String,
    /// Arranque, para el desplazamiento en ms de cada línea.
    pub t0: Instant,
    /// Última vez que se guardó un fotograma clave.
    pub last_key: Instant,
    /// Quién es quién. Se muestra el **nickname**, no el uuid: al reconectar,
    /// `rebind_seat` le cambia el uuid a media partida (y `rec_rebind` apunta
    /// el nuevo aquí) y el mismo jugador aparecería partido en dos.
    pub nicks: HashMap<Uuid, String>,
}

/// Cada cuánto se guarda el estado entero.
const KEYFRAME_EVERY: Duration = Duration::from_millis(2000);

/// Lo que dura una pelea. Estaba escrito a mano en tres sitios —el estado, el
/// mensaje que lo anuncia y el bucle que lo cuenta—, así que cambiarlo pedía
/// acertar los tres.
const QTE_MS: u64 = 3000;
/// Cada cuánto se manda el marcador durante la pelea.
const QTE_TICK_MS: u64 = 500;
/// Ronda extra de muerte súbita cuando una pelea acaba en empate de clicks.
const SUDDEN_MS: u64 = 1000;
/// Marcador durante la muerte súbita (más corto: la ronda dura 1 s).
const SUDDEN_TICK_MS: u64 = 250;
/// Rondas extra como máximo; si siguen empatados, al azar.
const MAX_TIEBREAKS: u32 = 3;

impl AppState {
    pub fn new() -> Self {
        Self {
            lobby_manager: Arc::new(LobbyManager::new()),
            connections: Arc::new(RwLock::new(HashMap::new())),
            take_intents: Arc::new(RwLock::new(HashMap::new())),
            rec: Arc::new(crate::record::Recorder::new(
                std::path::PathBuf::from("recordings"),
            )),
            ratings: Arc::new(crate::ratings::Ratings::load(
                std::path::PathBuf::from("ratings.json"),
            )),
            grabando: Arc::new(RwLock::new(HashMap::new())),
            last_seen: Arc::new(std::sync::Mutex::new(HashMap::new())),
            desync_seen: Arc::new(std::sync::Mutex::new(HashMap::new())),
            chat_last: Arc::new(std::sync::Mutex::new(HashMap::new())),
            feeds: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            started: Instant::now(),
            recent_takes: Arc::new(std::sync::Mutex::new(Default::default())),
            rtts: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Cierra las grabaciones de partidas que ya no existen.
    ///
    /// No todas las partidas acaban por la puerta: si todo el mundo cierra la
    /// pestaña a la vez —medido: los cuatro en el mismo milisegundo—, cada
    /// desconexión ve a los otros tres todavía dentro, nadie cruza el umbral
    /// que cancela la partida, y el fichero se quedaría abierto para siempre.
    /// Esto lo recoge unos segundos después.
    pub fn spawn_recording_sweeper(&self) {
        let state = self.clone();
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(5)).await;
                let abiertas: Vec<String> = state.grabando.read().await.keys().cloned().collect();
                for lobby_id in abiertas {
                    let viva = state.lobby_manager.get_lobby(&lobby_id).await
                        .is_some_and(|l| l.status == LobbyStatus::Playing
                                         && l.game_state.is_some());
                    if !viva {
                        state.rec_close(&lobby_id, "abandoned").await;
                    }
                }
            }
        });
    }

    /// Envía un mensaje a todos los jugadores de un lobby
    async fn broadcast_to_lobby(&self, lobby_id: &str, message: ServerMessage) {
        if let Some(lobby) = self.lobby_manager.get_lobby(lobby_id).await {
            // Se graba aquí, en el cuello de botella, y no en cada sitio que
            // manda algo: así un mensaje nuevo queda grabado sin que nadie
            // tenga que acordarse. Y `get_lobby` ya devuelve una copia entera
            // del estado, así que el fotograma clave sale gratis.
            self.rec_broadcast(lobby_id, &lobby, &message).await;

            let connections = self.connections.read().await;

            // Los espectadores reciben lo mismo que la sala, y solo eso: como
            // nunca pasan por `send_to_player`, no les llega ninguna mano
            // privada. El filtro lo hace la forma del protocolo, no un `if`.
            for player in lobby.players.iter().chain(&lobby.spectators) {
                if let Some(sender) = connections.get(&player.id) {
                    let _ = sender.send(message.clone());
                }
            }
        }
    }

    /// Envía un mensaje a un jugador específico
    async fn send_to_player(&self, player_id: &Uuid, message: ServerMessage) {
        self.rec_private(player_id, &message).await;
        let connections = self.connections.read().await;
        if let Some(sender) = connections.get(player_id) {
            let _ = sender.send(message);
        }
    }
}

// ─── Grabación ────────────────────────────────────────────────────────────
//
// Todo lo de aquí es infalible a propósito: se traga sus errores y nunca
// devuelve nada que haya que comprobar. Grabar no puede romper una partida.

impl AppState {
    /// Empieza a grabar. Se llama justo al arrancar la partida, antes de
    /// mandarle a cada uno su `GameStart`, para que esos mensajes privados
    /// —que traen la mano de cada jugador— entren en el fichero.
    async fn rec_open(&self, lobby_id: &str, lobby: &crate::game::Lobby) {
        let Some(gs) = lobby.game_state.as_ref() else { return };

        let started_ms = crate::record::now_ms();
        let file = format!("{started_ms}-{lobby_id}.jsonl");

        // El mapa de cartas va en la cabecera y no se deduce: `generate_deck`
        // baraja y recorta las prendas, así que `id / 4` NO es la prenda. Sin
        // este mapa una grabación no se puede dibujar.
        let mut cards = serde_json::Map::new();
        let mut anota = |c: &crate::game::Card| {
            cards.insert(
                c.id.to_string(),
                serde_json::json!({ "c": c.clothing_type,
                                    "n": crate::game::get_clothing_name(c.clothing_type) }),
            );
        };
        for c in &gs.center_cards { anota(c); }
        for p in &gs.players {
            for set in &p.sets {
                for c in set.iter().flatten() { anota(c); }
            }
        }

        let nicks: HashMap<Uuid, String> =
            gs.players.iter().map(|p| (p.id, p.nickname.clone())).collect();

        let cabecera = serde_json::json!({
            "t": "header", "v": 1,
            "lobby": lobby_id,
            "started_ms": started_ms,
            "players": gs.players.iter().map(|p| serde_json::json!({
                "nick": p.nickname,
                "bot": lobby.players.iter().any(|lp| lp.id == p.id && lp.is_bot),
            })).collect::<Vec<_>>(),
            "cards": cards,
        });
        self.rec.open(&file, format!("{cabecera}\n"));

        let ahora = Instant::now();
        self.grabando.write().await.insert(lobby_id.to_string(), RecState {
            file,
            t0: ahora,
            // Se fuerza el primero: `last_key` muy atrás.
            last_key: ahora - KEYFRAME_EVERY * 2,
            nicks,
        });
    }

    /// Un mensaje que va a toda la sala, más el fotograma clave si toca.
    async fn rec_broadcast(&self, lobby_id: &str, lobby: &crate::game::Lobby, msg: &ServerMessage) {
        // El chat no se graba (ver `rec_private`), ni la votación de la sala de
        // espera (puede llegar su cierre ya empezada la partida).
        if matches!(msg, ServerMessage::Chat { .. } | ServerMessage::ChatHistory { .. }
            | ServerMessage::KickPoll { .. } | ServerMessage::KickPollEnded { .. }) {
            return;
        }
        let mut mapa = self.grabando.write().await;
        let Some(est) = mapa.get_mut(lobby_id) else { return };

        // `GameOver` obliga a guardar estado: una línea después, en
        // `game_state = None`, ya no hay nada que guardar.
        let final_de_partida = matches!(msg, ServerMessage::GameOver { .. });
        if final_de_partida || est.last_key.elapsed() >= KEYFRAME_EVERY {
            if let Some(gs) = lobby.game_state.as_ref() {
                // Quién está conectado y cuánto lleva callado cada uno: la
                // mitad de lo que hace falta para entender una caída, y no se
                // veía en ninguna parte de la grabación.
                let conn: serde_json::Map<String, serde_json::Value> = {
                    let vistos = self.last_seen.lock().map(|v| v.clone()).unwrap_or_default();
                    lobby.players.iter().map(|p| (p.nickname.clone(), serde_json::json!({
                        "ok": p.disconnected_at.is_none(),
                        "silencio_ms": vistos.get(&p.id).map(|t| t.elapsed().as_millis() as u64),
                    }))).collect()
                };
                let linea = keyframe_json(gs, est.t0.elapsed().as_millis() as u64, conn);
                self.rec.line(&est.file, linea);
                est.last_key = Instant::now();
            }
        }

        let linea = serde_json::json!({
            "t": "out",
            "ms": est.t0.elapsed().as_millis() as u64,
            "w": crate::record::now_ms(),
            "m": msg,
        });
        self.rec.line(&est.file, format!("{linea}\n"));
    }

    /// Un mensaje que va a UNA persona. Es la mitad que ningún cliente puede
    /// grabar por su cuenta, y por eso esto vive en el servidor.
    async fn rec_private(&self, player_id: &Uuid, msg: &ServerMessage) {
        // El secreto del asiento NO se graba: `/api/recordings` es público y
        // se puede leer con la partida en curso, así que un secreto ahí sería
        // regalar el asiento a quien mire la lista.
        if matches!(msg, ServerMessage::SeatToken { .. }) {
            return;
        }
        // Ni el chat: es de la sala de espera y las grabaciones son públicas.
        if matches!(msg, ServerMessage::Chat { .. } | ServerMessage::ChatHistory { .. }) {
            return;
        }
        let mapa = self.grabando.read().await;
        // El mapa tiene una entrada por partida en curso: buscar ahí es más
        // barato que mantener un índice jugador→sala aparte.
        let Some(est) = mapa.values().find(|e| e.nicks.contains_key(player_id)) else { return };
        let linea = serde_json::json!({
            "t": "out",
            "ms": est.t0.elapsed().as_millis() as u64,
            "w": crate::record::now_ms(),
            "to": est.nicks.get(player_id),
            "m": msg,
        });
        self.rec.line(&est.file, format!("{linea}\n"));
    }

    /// Lo que MANDA un jugador: la "línea de tiempo de acciones". "¿Llegó mi
    /// toque?" es la mitad de cualquier fallo que se compare con un vídeo del
    /// móvil, y los bots pasan por aquí también, así que sus decisiones quedan
    /// grabadas gratis.
    async fn rec_in(&self, player_id: &Uuid, msg: &ClientMessage) {
        let mapa = self.grabando.read().await;
        let Some(est) = mapa.values().find(|e| e.nicks.contains_key(player_id)) else { return };
        // Sin el secreto del asiento (ver `rec_private`).
        let mut m = serde_json::to_value(msg).unwrap_or_default();
        if let Some(obj) = m.as_object_mut() {
            obj.remove("seat_token");
        }
        let linea = serde_json::json!({
            "t": "in",
            "ms": est.t0.elapsed().as_millis() as u64,
            "w": crate::record::now_ms(),
            "from": est.nicks.get(player_id),
            "m": m,
        });
        self.rec.line(&est.file, format!("{linea}\n"));
    }

    /// Quien recupera su asiento llega con otro uuid; sin esto sus mensajes
    /// dejaban de grabarse en cuanto volvía.
    async fn rec_rebind(&self, old: &Uuid, new: &Uuid) {
        let mut mapa = self.grabando.write().await;
        for est in mapa.values_mut() {
            if let Some(nick) = est.nicks.get(old).cloned() {
                est.nicks.insert(*new, nick);
            }
        }
    }

    /// El ping que informa el propio cliente. Es lo que dice si una pelea se
    /// perdió por lentitud de dedos o de red.
    async fn rec_ping(&self, player_id: &Uuid, rtt_ms: u32) {
        let mapa = self.grabando.read().await;
        let Some(est) = mapa.values().find(|e| e.nicks.contains_key(player_id)) else { return };
        let linea = serde_json::json!({
            "t": "ping",
            "ms": est.t0.elapsed().as_millis() as u64,
            "player": est.nicks.get(player_id),
            "rtt": rtt_ms,
        });
        self.rec.line(&est.file, format!("{linea}\n"));
    }

    /// Una línea que NO es un mensaje sino algo que pasó en el servidor: una
    /// conexión que se cierra, la gracia que empieza, un desajuste. Es lo que
    /// faltaba para contar una caída sin ir al log de pm2 (que va en UTC, con
    /// colores y mezclado con todas las salas).
    ///
    /// `t` es el tipo de línea (`conn`, `desync`…); `extra` va tal cual dentro.
    async fn rec_line_lobby(&self, lobby_id: &str, t: &str, extra: serde_json::Value) {
        let mapa = self.grabando.read().await;
        let Some(est) = mapa.get(lobby_id) else { return };
        self.rec_line_est(est, t, extra, None);
    }

    /// Lo mismo, para una conexión: busca su sala y añade el apodo.
    async fn rec_line_player(&self, player_id: &Uuid, t: &str, extra: serde_json::Value) {
        let mapa = self.grabando.read().await;
        let Some(est) = mapa.values().find(|e| e.nicks.contains_key(player_id)) else { return };
        self.rec_line_est(est, t, extra, est.nicks.get(player_id));
    }

    fn rec_line_est(&self, est: &RecState, t: &str, extra: serde_json::Value, player: Option<&String>) {
        let mut linea = serde_json::json!({
            "t": t,
            "ms": est.t0.elapsed().as_millis() as u64,
            "w": crate::record::now_ms(),
        });
        if let Some(obj) = linea.as_object_mut() {
            if let Some(nick) = player {
                obj.insert("player".into(), serde_json::Value::String(nick.clone()));
            }
            if let Some(e) = extra.as_object() {
                for (k, v) in e {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        self.rec.line(&est.file, format!("{linea}\n"));
    }

    /// Cierra la grabación. Hay que llamarlo por los DOS caminos por los que
    /// acaba una partida —final normal y cancelación—: si falta uno, ese
    /// fichero se queda abierto para siempre. Es idempotente.
    async fn rec_close(&self, lobby_id: &str, reason: &str) {
        let Some(est) = self.grabando.write().await.remove(lobby_id) else { return };
        let linea = serde_json::json!({
            "t": "end",
            "ms": est.t0.elapsed().as_millis() as u64,
            "w": crate::record::now_ms(),
            "reason": reason,
        });
        self.rec.line(&est.file, format!("{linea}\n"));
        self.rec.close(&est.file);
    }
}

/// El estado de verdad en un instante, con las cartas por id.
///
/// Sirve para dos cosas, y la segunda es la importante: además de poder saltar
/// a cualquier punto sin rehacer la partida entera, el visor puede comparar lo
/// que reconstruyó con esto. Si no cuadra, acaba de encontrar un fallo.
fn keyframe_json(
    gs: &crate::game::models::GameState,
    ms: u64,
    conn: serde_json::Map<String, serde_json::Value>,
) -> String {
    let jugadores: serde_json::Map<String, serde_json::Value> = gs.players.iter()
        .map(|p| (p.nickname.clone(), serde_json::to_value(player_snapshot(p)).unwrap_or_default()))
        .collect();

    let linea = serde_json::json!({
        "t": "key",
        "ms": ms,
        "w": crate::record::now_ms(),
        "center": gs.center_cards.iter().map(|c| c.id).collect::<Vec<_>>(),
        "players": jugadores,
        "conn": conn,
        "qtes": spectator_qtes(gs),
    });
    format!("{linea}\n")
}

/// Un jugador, por ids de carta: su mano entera y lo que se ve de su racha.
///
/// **La usan a la vez** el fotograma clave de las grabaciones y la foto que
/// recibe quien mira en directo, para que los dos vean lo mismo y no puedan
/// separarse. Cambiar un campo aquí cambia las dos.
fn player_snapshot(p: &crate::game::models::PlayerState) -> crate::game::messages::SpectatorPlayer {
    crate::game::messages::SpectatorPlayer {
        sets: p.sets.iter()
            .map(|s| s.iter().map(|c| c.map(|c| c.id)).collect())
            .collect(),
        cur: p.current_set_index,
        flip: p.flipped_sets,
        owed: p.owed_slot,
        mult: p.combo_multiplier_x100(),
        pts: p.combo_points,
        frenzy: p.frenzy_ready,
        fin: p.finished_position,
        verif: p.is_verifying,
    }
}

/// Las peleas en marcha: la carta en disputa y quién la pelea.
fn spectator_qtes(gs: &crate::game::models::GameState) -> Vec<crate::game::messages::SpectatorQte> {
    gs.active_qtes.iter().map(|q| crate::game::messages::SpectatorQte {
        card: q.card_id,
        players: q.participants.iter().map(|(_, n)| n.clone()).collect(),
    }).collect()
}

/// Lo que ve quien mira: la mano de todos y el centro, por ids.
fn spectator_state_msg(gs: &crate::game::models::GameState) -> ServerMessage {
    ServerMessage::SpectatorState {
        players: gs.players.iter().map(|p| (p.nickname.clone(), player_snapshot(p))).collect(),
        center: gs.center_cards.iter().map(|c| c.id).collect(),
        qtes: spectator_qtes(gs),
    }
}

/// La tabla de cartas de la partida (id → prenda y nombre): el centro y la mano
/// de cada uno. Con ella se dibuja cualquier mano a partir de ids.
fn spectator_cards_msg(gs: &crate::game::models::GameState) -> ServerMessage {
    let mut cards = std::collections::BTreeMap::new();
    let mut anota = |c: &crate::game::Card| {
        cards.insert(c.id, crate::game::messages::SpectatorCard {
            c: c.clothing_type,
            n: crate::game::get_clothing_name(c.clothing_type).to_string(),
        });
    };
    for c in &gs.center_cards { anota(c); }
    for p in &gs.players {
        for set in &p.sets {
            for c in set.iter().flatten() { anota(c); }
        }
    }
    ServerMessage::SpectatorCards { cards }
}

/// Cada cuánto se mira si hay algo nuevo que enseñar a quien mira.
const SPECTATOR_TICK: Duration = Duration::from_millis(200);

/// Le manda a quien entra a mirar (o a quien esperaba hueco cuando arranca una
/// partida) lo necesario para verla: el `GameStart` de siempre, sin sets
/// propios, la tabla de cartas y la mano de todos.
async fn send_spectator_start(state: &AppState, lobby: &crate::game::Lobby, spectator_id: Uuid) {
    let Some(gs) = lobby.game_state.as_ref() else { return };
    let (center, _, _) = snapshot(lobby);
    state.send_to_player(&spectator_id, ServerMessage::GameStart {
        your_sets: Vec::new(),
        center_cards: center,
        current_set: 0,
        players: lobby.players.iter().map(|p| p.nickname.clone()).collect(),
    }).await;
    state.send_to_player(&spectator_id, spectator_cards_msg(gs)).await;
    state.send_to_player(&spectator_id, spectator_state_msg(gs)).await;
}

/// Un reloj por sala que, mientras dura la partida, manda la mano de todos a
/// quien mira **cuando algo cambia**. Con uno por sala y no un aviso en cada
/// sitio que toca el estado (hay una decena) no se puede olvidar ninguno, y el
/// coste está acotado: como mucho 5 mensajes por segundo por espectador.
///
/// Si ya hay uno para esta sala no hace nada. Acaba solo cuando la sala deja de
/// estar en partida; si la siguiente arranca justo entonces, se relanza.
fn spawn_spectator_feed(state: &AppState, lobby_id: &str) {
    {
        let mut activos = state.feeds.lock().unwrap_or_else(|e| e.into_inner());
        if !activos.insert(lobby_id.to_string()) {
            return;
        }
    }
    let state = state.clone();
    let lobby_id = lobby_id.to_string();
    tokio::spawn(async move {
        let mut ultimo: Option<String> = None;
        loop {
            sleep(SPECTATOR_TICK).await;
            let Some(lobby) = state.lobby_manager.get_lobby(&lobby_id).await else { break };
            if lobby.status != LobbyStatus::Playing { break }
            let Some(gs) = lobby.game_state.as_ref() else { break };
            if lobby.spectators.is_empty() {
                ultimo = None;   // al entrar el siguiente se le manda la foto en el acto
                continue;
            }
            let msg = spectator_state_msg(gs);
            let huella = serde_json::to_string(&msg).unwrap_or_default();
            if ultimo.as_deref() == Some(huella.as_str()) { continue }
            for s in &lobby.spectators {
                state.send_to_player(&s.id, msg.clone()).await;
            }
            ultimo = Some(huella);
        }
        state.feeds.lock().unwrap_or_else(|e| e.into_inner()).remove(&lobby_id);
        // Si arrancó otra partida mientras esta salía, que no se quede sin reloj.
        if state.lobby_manager.get_lobby(&lobby_id).await
            .is_some_and(|l| l.status == LobbyStatus::Playing)
        {
            spawn_spectator_feed(&state, &lobby_id);
        }
    });
}

/// Handler para el upgrade de WebSocket
const MAX_MENSAJE: usize = 16 * 1024;

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
) -> Response {
    // Ningún mensaje del cliente pasa de ~1 KB (las notas, el más grande, se cortan a 600 B
    // de detalle): sin tope, axum acepta hasta 64 MB y los parsea antes de mirar nada.
    ws.max_message_size(MAX_MENSAJE).max_frame_size(MAX_MENSAJE)
        .on_upgrade(|socket| handle_socket(socket, state))
}

/// Maneja una conexión WebSocket individual
async fn handle_socket(socket: WebSocket, state: AppState) {
    let (mut ws_sender, mut ws_receiver) = socket.split();

    let player_id = Uuid::new_v4();
    let mut current_lobby: Option<String> = None;

    tracing::info!("🔌 Nuevo cliente WebSocket conectado: {}", player_id);

    // Crear canal para este jugador
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMessage>();

    // Registrar la conexión
    {
        let mut connections = state.connections.write().await;
        connections.insert(player_id, tx.clone());
    }

    // Tarea para enviar mensajes desde el canal al WebSocket
    let send_task = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            if let Ok(text) = serde_json::to_string(&message) {
                if ws_sender.send(Message::Text(text)).await.is_err() {
                    break;
                }
            }
        }
    });

    // Lo primero, la versión: antes que cualquier otra cosa, para que una pestaña
    // vieja la vea nada más reconectar tras un despliegue.
    let _ = tx.send(ServerMessage::Hello { version: crate::debug::version().to_string() });

    // Enviar mensaje de bienvenida
    let welcome_msg = lobby_list_msg(&state).await;
    let _ = tx.send(welcome_msg);

    // Loop principal de mensajes del cliente.
    //
    // Con un límite de silencio EN PARTIDA. Antes se esperaba sin tiempo
    // máximo y un socket muerto (la red se cae sin avisar) tardaba ~100 s en
    // notarse, lo que dejaba a los demás mirando a alguien que ya no estaba y
    // retrasaba lo que viene después (la gracia de 30 s). En partida el cliente
    // manda un ping cada 3 s —medido: el mayor silencio de una persona activa
    // fue 4,7 s—, así que 20 s sin nada es una conexión muerta. Fuera de
    // partida no se aplica: el cliente solo pinga cada 25 s y un teléfono que
    // se va a otra app a mandar el código de la sala no debe perder su sitio.
    let mut ultimo = Instant::now();
    let mut motivo = "cierre";
    loop {
        let sig = match tokio::time::timeout(IDLE_CHECK, ws_receiver.next()).await {
            Ok(sig) => sig,
            Err(_) => {
                let en_partida = match current_lobby.as_deref() {
                    Some(id) => state.lobby_manager.get_lobby(id).await
                        .is_some_and(|l| l.status == LobbyStatus::Playing),
                    None => false,
                };
                if en_partida && crate::debug::silent_too_long(ultimo, IDLE_IN_GAME) {
                    tracing::info!(
                        "🔇 {} lleva {} s sin decir nada en partida: se da por caído",
                        player_id, ultimo.elapsed().as_secs()
                    );
                    motivo = "silencio";
                    break;
                }
                continue;
            }
        };
        let Some(msg) = sig else { break };
        ultimo = Instant::now();
        if let Ok(mut vistos) = state.last_seen.lock() {
            vistos.insert(player_id, ultimo);
        }
        match msg {
            Ok(Message::Text(text)) => {
                // Parsear mensaje del cliente
                match serde_json::from_str::<ClientMessage>(&text) {
                    Ok(mut client_msg) => {
                        // El apodo es la identidad en la sala (Elo, peleas, verificación): se
                        // limpia como el chat antes de usarlo. Aquí y no en handle_client_message:
                        // los bots entran por ella con su «🤖 Bot n», que es justo lo que se quita.
                        if let ClientMessage::CreateLobby { nickname, .. } | ClientMessage::QuickMatch { nickname, .. }
                            | ClientMessage::JoinLobby { nickname, .. } = &mut client_msg
                        {
                            match crate::chat::clean_nick(nickname) {
                                Some(n) => *nickname = n,
                                None => {
                                    let _ = tx.send(ServerMessage::error("bad_nick", "Ese nombre no vale: escribe otro"));
                                    continue;
                                }
                            }
                        }
                        handle_client_message(
                            client_msg,
                            player_id,
                            &mut current_lobby,
                            &state,
                        ).await;
                    }
                    Err(e) => {
                        tracing::warn!("mensaje que no se entiende de {}: {}", player_id, e);
                        let error_msg = ServerMessage::error("bad_message", &format!("Mensaje inválido: {}", e));
                        let _ = tx.send(error_msg);
                    }
                }
            }
            Ok(Message::Close(_)) => {
                tracing::info!("Cliente cerró conexión limpiamente: {}", player_id);
                motivo = "cierre limpio";
                break;
            }
            Err(e) => {
                // "connection reset without closing handshake" es normal cuando el navegador
                // cierra la pestaña abruptamente — no es un error del servidor
                tracing::debug!("Conexión WebSocket cerrada abruptamente ({}): {}", player_id, e);
                motivo = "error";
                break;
            }
            _ => {}
        }
    }

    // Cleanup: remover del mapa de conexiones primero
    {
        let mut connections = state.connections.write().await;
        connections.remove(&player_id);
    }
    send_task.abort();
    let silencio_ms = ultimo.elapsed().as_millis() as u64;
    if let Ok(mut vistos) = state.last_seen.lock() { vistos.remove(&player_id); }
    if let Ok(mut chat) = state.chat_last.lock() { chat.remove(&player_id); }
    if let Ok(mut d) = state.desync_seen.lock() { d.remove(&player_id); }
    if let Ok(mut r) = state.rtts.lock() { r.remove(&player_id); }
    if current_lobby.is_some() {
        state.rec_line_player(&player_id, "conn", serde_json::json!({
            "kind": "close", "motivo": motivo, "silencio_ms": silencio_ms,
        })).await;
    }

    // Si estaba en un lobby, decidir qué hacer con su sitio.
    if let Some(lobby_id) = &current_lobby {
        leave_current_lobby(&state, player_id, lobby_id, false).await;
    }

    tracing::info!("🔌 Conexión WebSocket cerrada: {}", player_id);
}

/// Qué pasa con el asiento de una conexión que se va de su sala.
///
/// `voluntary`: pulsó "Salir" (o abrió otra sala con la misma conexión), no se
/// le cayó la red. Importa en un único sitio: una sala que se queda sin nadie.
/// Si fue una caída se guarda un rato, sin listarse, para volver con el código
/// tras un F5; si se fue a propósito, deja de existir ya.
///
/// Antes esto vivía dentro de `handle_socket`, así que solo se ejecutaba al
/// cerrarse el socket. Y "Salir" solo cambiaba de pantalla: el asiento seguía,
/// la sala seguía listada y el apodo seguía ocupado.
async fn leave_current_lobby(state: &AppState, player_id: Uuid, lobby_id: &str, voluntary: bool) {
    let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await else { return };

    // En plena partida NO se le quita el sitio a quien juega: se le espera.
    //
    // Antes un solo corte de conexión cancelaba la partida de todos, y lo hacía
    // porque quitarle el sitio le borraba las 24 cartas — con 4 cartas por
    // prenda, eso dejaba media partida sin poder completarse. Ahora sus cartas
    // se quedan en la mesa, los demás siguen jugando, y solo si no vuelve en
    // GRACE_PERIOD se redimensiona la partida retirando prendas enteras.
    //
    // Tampoco se cancela al instante cuando se cae la única persona o falta
    // gente para seguir (2026-09-30: la única persona contra un bot se cayó, la
    // partida se canceló en el mismo milisegundo y no tuvo a qué volver). Se
    // espera igual; `run_grace_period` decide al cumplirse el plazo.
    if lobby.status == LobbyStatus::Playing && !lobby.is_spectator(&player_id) {
        // Sola contra bots: nadie más espera, se le da más tiempo (GRACE_SOLO).
        let gracia = if lobby.otra_persona_conectada(&player_id) { GRACE_PERIOD } else { GRACE_SOLO };
        if let Some(nickname) = lobby.mark_disconnected(&player_id) {
            tracing::info!(
                "⏳ {} ({}) se cayó en partida; {}s para volver",
                nickname, player_id, gracia.as_secs()
            );
            lobby.commit().await;
            state.rec_line_lobby(lobby_id, "conn", serde_json::json!({
                "kind": "grace_start", "player": nickname, "secs": gracia.as_secs(),
                "voluntaria": voluntary,
            })).await;
            state.broadcast_to_lobby(lobby_id, ServerMessage::PlayerDisconnected {
                nickname,
                seconds: gracia.as_secs(),
            }).await;
            tokio::spawn(run_grace_period(state.clone(), lobby_id.to_string(), player_id, voluntary, gracia));
        }
        // Si no está en `players`, su asiento ya lo tomó otra conexión suya
        // (`rebind_seat`): este cierre ya no pinta nada.
        return;
    }

    let Some(nickname) = lobby.remove_player(&player_id) else { return };
    tracing::info!("🚪 {} ({}) salió del lobby {}", nickname, player_id, lobby_id);

    // Con la sala en espera, el hueco que deja es de quien esperaba plaza (la
    // mesa estaba llena al acabar la partida). Antes de mirar si queda alguien:
    // una sala con gente esperando no está vacía.
    let sentados = if lobby.status != LobbyStatus::Playing {
        lobby.promote_spectators()
    } else {
        Vec::new()
    };

    if lobby.players.is_empty() {
        let mirones = !lobby.spectators.is_empty();
        if voluntary && !mirones {
            // Se fue la última persona a propósito: la sala deja de existir.
            state.lobby_manager.remove_lobby(lobby_id).await;
            tracing::info!("🚪 sala {} cerrada: se fue la última persona", lobby_id);
        } else {
            // Se queda en `Waiting` a propósito (ver `remove_player`) para que
            // quien se cayó pueda volver a su misma sala; y con quien miraba por
            // gusto dentro, que se entera de que la mesa quedó vacía.
            lobby.countdown = None;
            let update = lobby_update_msg(state, &lobby);
            lobby.commit().await;
            if mirones {
                state.broadcast_to_lobby(lobby_id, update).await;
            }
        }
        state.take_intents.write().await.remove(lobby_id);
        return;
    }

    // Un mirón que se va en plena partida no mueve nada de la sala de espera.
    let en_partida = lobby.status == LobbyStatus::Playing;
    let update = lobby_update_msg(state, &lobby);
    let cuenta = lobby.countdown_sync();
    lobby.commit().await;

    if !sentados.is_empty() {
        // Su asiento nuevo trae su secreto: el mirón no tenía ninguno.
        send_seat_tokens(state, lobby_id).await;
    }
    if !en_partida {
        state.broadcast_to_lobby(lobby_id, update).await;
        countdown_notify(state, lobby_id, cuenta, "left").await;
        if voluntary {
            retire_orphan_bots(state, lobby_id).await;
        } else {
            // Se le cayó la conexión (el móvil, al cambiar de app): la sala con
            // sus bots le espera GRACE_SOLO. Si para entonces no ha vuelto
            // ninguna persona, se cierra (retire_orphan_bots lo comprueba).
            let (state, lobby_id) = (state.clone(), lobby_id.to_string());
            tokio::spawn(async move {
                sleep(GRACE_SOLO).await;
                retire_orphan_bots(&state, &lobby_id).await;
            });
        }
    }
}

/// Sienta a quien esperaba plaza cuando se libera una (se echó un bot). Solo con
/// la sala en espera y sitio libre; no hace nada si no hay nadie esperando.
/// (Cuando se va una persona lo hace `leave_current_lobby` en el mismo paso.)
async fn seat_waiting_spectators(state: &AppState, lobby_id: &str) {
    let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await else { return };
    if lobby.status == LobbyStatus::Playing || lobby.spectators.is_empty() || lobby.is_full() {
        return;
    }
    let sentados = lobby.promote_spectators();
    if sentados.is_empty() {
        return;
    }
    let update = lobby_update_msg(state, &lobby);
    lobby.commit().await;
    send_seat_tokens(state, lobby_id).await;
    state.broadcast_to_lobby(lobby_id, update).await;
}

/// Compara lo que el cliente dice tener (nota `state`) con el tablero del
/// servidor. Si no cuadra **en dos muestras seguidas con la misma diferencia**
/// lo apunta en la grabación como `desync`, con las diferencias exactas.
///
/// Una sola muestra no vale: una jugada en vuelo (la respuesta del servidor
/// aún no ha llegado) produce una diferencia que no es ningún fallo. El cliente
/// manda una muestra cada 5 s, así que lo que se repite dura de verdad.
async fn check_desync(state: &AppState, player_id: Uuid, lobby_id: &str, detail: &serde_json::Value) {
    let Ok(cli) = serde_json::from_value::<crate::debug::ClientState>(detail.clone()) else { return };
    let Some(lobby) = state.lobby_manager.get_lobby(lobby_id).await else { return };
    if lobby.status != LobbyStatus::Playing { return }
    let Some(gs) = lobby.game_state.as_ref() else { return };
    let Some(p) = gs.players.iter().find(|p| p.id == player_id) else { return };

    let mano: Vec<Vec<Option<u32>>> = p.sets.iter()
        .map(|s| s.iter().map(|c| c.map(|c| c.id)).collect())
        .collect();
    let centro: Vec<u32> = gs.center_cards.iter().map(|c| c.id).collect();
    let diff = crate::debug::diff_state(&mano, &centro, &cli);

    let avisar = {
        let Ok(mut vistos) = state.desync_seen.lock() else { return };
        match diff {
            None => { vistos.remove(&player_id); None }
            Some(d) => match vistos.get_mut(&player_id) {
                // La misma diferencia otra vez, y no demasiado tarde.
                Some(prev) if prev.diff == d => {
                    if !prev.reported && prev.at.elapsed() <= Duration::from_secs(20) {
                        prev.reported = true;
                        Some(d)
                    } else {
                        None
                    }
                }
                _ => {
                    vistos.insert(player_id, DesyncSeen { diff: d, at: Instant::now(), reported: false });
                    None
                }
            },
        }
    };
    if let Some(d) = avisar {
        tracing::warn!("⚠️ el tablero de {} no cuadra con el del servidor: {:?}", p.nickname, d);
        state.rec_line_lobby(lobby_id, "desync", serde_json::json!({
            "player": p.nickname, "diff": d,
        })).await;
    }
}

/// Si en la sala solo quedan bots, se cierra: los bots se van y la sala deja
/// de existir. Sin esto un bot se quedaba sentado para siempre en una sala
/// "abierta con 1 jugador" (visto en beta el 2026-09-28). Una persona caída
/// dentro del periodo de gracia cuenta como persona: puede volver. Una sala
/// vacía SIN bots se sigue guardando un rato para volver con el código.
async fn retire_orphan_bots(state: &AppState, lobby_id: &str) {
    let Some(lobby) = state.lobby_manager.get_lobby(lobby_id).await else { return };
    // Quien mira por gusto sigue dentro: puede sentarse con ellos.
    if lobby.players.is_empty() || lobby.players.iter().any(|p| !p.is_bot) || !lobby.spectators.is_empty() {
        return;
    }
    let bots: Vec<Uuid> = lobby.players.iter().map(|p| p.id).collect();
    for bot_id in &bots {
        crate::bot::remove_bot(state, lobby_id, *bot_id).await;
    }
    state.lobby_manager.remove_lobby(lobby_id).await;
    state.take_intents.write().await.remove(lobby_id);
    tracing::info!("🚪 sala {} cerrada: solo quedaban {} bot(s)", lobby_id, bots.len());
}

/// Le manda a una persona su mano y el centro tal como los tiene el servidor
/// (`SetsResynced`: el cliente y el bot ya lo tratan como "esto es lo que hay",
/// sin tocar la racha) y lo deja en la grabación como línea `resync`.
async fn resync_hand(
    state: &AppState,
    player_id: Uuid,
    gs: &crate::game::models::GameState,
    motivo: &str,
) {
    let Some(p) = gs.players.iter().find(|p| p.id == player_id) else { return };
    let your_sets: Vec<Vec<Option<CardInfo>>> = p.sets.iter().map(|s| set_to_info(s)).collect();
    let center_cards: Vec<CardInfo> = gs.center_cards.iter().map(|&c| CardInfo::from(c)).collect();
    tracing::warn!("🔁 {}: lo que cree no es lo que hay ({}); se le reenvía su mano", p.nickname, motivo);
    state.rec_line_player(&player_id, "resync", serde_json::json!({ "motivo": motivo })).await;
    state.send_to_player(&player_id, ServerMessage::SetsResynced { your_sets, center_cards }).await;
}

/// Centro, progreso y cuánta gente mira: los tres campos de un `GameUpdate`.
///
/// Los mirones viajan aquí y no en un mensaje aparte porque esto ya sale en
/// cada movimiento de carta; un mensaje propio sería otra cosa que mantener al
/// día para enseñar un número.
fn snapshot(lobby: &crate::game::Lobby) -> (Vec<CardInfo>, Vec<PlayerProgress>, usize) {
    let mirones = lobby.spectators.len();
    let Some(gs) = lobby.game_state.as_ref() else { return (vec![], vec![], mirones) };
    let center = gs.center_cards.iter().map(|&c| CardInfo::from(c)).collect();
    let progress = gs.players.iter().map(|p| PlayerProgress {
        nickname: p.nickname.clone(),
        completed_sets: p.count_completed_sets(),
        finished: p.finished_position.is_some(),
        on_fire: p.is_on_fire(),
    }).collect();
    (center, progress, mirones)
}

/// Maneja un mensaje del cliente y envía respuestas vía broadcast
/// `pub(crate)` porque los bots la llaman directamente: no tienen socket, pero
/// esta función nunca lo necesitó — le basta el id, la sala y el estado.
pub(crate) async fn handle_client_message(
    msg: ClientMessage,
    player_id: Uuid,
    current_lobby: &mut Option<String>,
    state: &AppState,
) {
    // Una nota demasiado grande ni se graba: la grabación es pública y tiene
    // tope de tamaño.
    if let ClientMessage::ClientNote { kind, detail } = &msg {
        if crate::debug::note_too_big(kind, detail) {
            return;
        }
    }

    // Lo que manda cada jugador, grabado antes de atenderlo. Los bots pasan
    // por aquí también, así que sus decisiones quedan registradas igual.
    // Salvo el chat: las grabaciones son públicas y se leen con la partida en
    // curso, y quien escribe en plena partida (que se rechaza más abajo) no ha
    // consentido que se publique.
    if !matches!(msg, ClientMessage::Chat { .. }) {
        state.rec_in(&player_id, &msg).await;
    }

    // Un espectador mira y poco más. Un solo guardia aquí en vez de nueve
    // comprobaciones repartidas por `drop_card`, `take_card`, `qte_click`,
    // `frenzy`, `give_up_card`, `flip_set`, `switch_set`,
    // `request_verification` y `set_ready`: un mensaje nuevo queda cubierto sin
    // que nadie tenga que acordarse.
    // Irse o abrir otra sala sí se le deja: el guardia lo dejaba sin salida, y
    // un mirón que volvía a "Crear sala" no creaba nada.
    // El chat también: quien espera plaza en la sala de espera puede escribir (el
    // manejador del chat ya lo rechaza en partida).
    // Lo mismo para quien ya terminó (ganó su puesto) o está verificando: sus sets
    // ya cuentan, y si siguiera soltando y cogiendo se llevaría cartas que otros
    // necesitan. Solo las jugadas de la partida; salir, chatear, etc. sí.
    let jugada = matches!(msg, ClientMessage::DropCard { .. } | ClientMessage::TakeCard { .. }
        | ClientMessage::FlipSet { .. } | ClientMessage::SwitchSet { .. } | ClientMessage::Frenzy);
    if !matches!(msg, ClientMessage::Ping { .. } | ClientMessage::ListLobbies
        | ClientMessage::LeaveLobby | ClientMessage::CreateLobby { .. }
        | ClientMessage::QuickMatch { .. } | ClientMessage::JoinLobby { .. }
        | ClientMessage::Chat { .. } | ClientMessage::SetSpectator { .. })
    {
        if let Some(id) = current_lobby.as_deref() {
            if state.lobby_manager.get_lobby(id).await.is_some_and(|l| {
                l.is_spectator(&player_id)
                    || (jugada && l.game_state.as_ref()
                        .and_then(|g| g.players.iter().find(|p| p.id == player_id))
                        .is_some_and(|p| p.finished_position.is_some() || p.is_verifying))
            }) {
                return;
            }
        }
    }

    // Una conexión, un asiento. Abrir o entrar en otra sala con la conexión ya
    // sentada es irse de la anterior; si no, el asiento viejo se quedaba
    // ocupando su sala y su apodo para siempre (el cliente de antes ni avisaba
    // al darle a "Salir").
    let abre_otra = match &msg {
        ClientMessage::CreateLobby { .. } | ClientMessage::QuickMatch { .. } => true,
        ClientMessage::JoinLobby { lobby_id, .. } => current_lobby.as_deref() != Some(lobby_id.as_str()),
        _ => false,
    };
    if abre_otra {
        if let Some(anterior) = current_lobby.take() {
            leave_current_lobby(state, player_id, &anterior, true).await;
        }
    }

    match msg {
        ClientMessage::CreateLobby { nickname, max_players, is_public, rating_key, taunt } => {
            let lobby_id = state.lobby_manager.create_lobby(max_players, is_public).await;
            enter_new_lobby(state, player_id, current_lobby, &lobby_id, nickname, rating_key, taunt).await;
        }

        ClientMessage::QuickMatch { nickname, rating_key, taunt } => {
            // Entrar en la sala pública más llena. Si no hay ninguna, se abre
            // una pública y se espera ahí. Los bots NO se añaden solos: el
            // cliente pregunta primero, porque alguien que pide partida rápida
            // normalmente quiere gente, no máquinas.
            let mut abierta = state.lobby_manager.fullest_open_lobby().await;
            // A una sala de la que te echaron no vuelves: se abre otra.
            if let Some(id) = abierta.as_deref() {
                if expulsado_de(state, id, &nickname, rating_key.as_deref(), None).await.is_some() {
                    abierta = None;
                }
            }
            match abierta {
                Some(lobby_id) => {
                    let live: std::collections::HashSet<Uuid> =
                        state.connections.read().await.keys().copied().collect();
                    match state.lobby_manager
                        .join_lobby(&lobby_id, player_id, nickname.clone(), &live).await
                    {
                        // `fullest_open_lobby` solo devuelve salas en espera, así
                        // que por aquí nunca se entra a mirar.
                        Ok((lobby, mirando)) => {
                            *current_lobby = Some(lobby_id.clone());
                            remember_rating_key(state, &lobby_id, player_id, rating_key).await;
                            remember_taunt(state, &lobby_id, player_id, taunt).await;
                            state.send_to_player(&player_id, ServerMessage::JoinedLobby {
                                lobby_id: lobby_id.clone(),
                                player_id: player_id.to_string(),
                                spectator: mirando,
                            }).await;
                            send_seat_token(state, &lobby, player_id).await;
                            send_lobby_update(state, &lobby_id).await;
                            send_chat_history(state, &lobby, player_id).await;
                        }
                        Err(_) => {
                            // Se llenó o arrancó entre la consulta y la
                            // entrada: abrir una nueva en vez de dar error.
                            let fresh = state.lobby_manager.create_lobby(8, true).await;
                            enter_new_lobby(state, player_id, current_lobby, &fresh, nickname, rating_key, taunt).await;
                        }
                    }
                }
                None => {
                    let fresh = state.lobby_manager.create_lobby(8, true).await;
                    enter_new_lobby(state, player_id, current_lobby, &fresh, nickname, rating_key, taunt).await;
                }
            }
        }

        ClientMessage::LeaveLobby => {
            if let Some(lobby_id) = current_lobby.take() {
                leave_current_lobby(state, player_id, &lobby_id, true).await;
            }
        }

        ClientMessage::JoinLobby { lobby_id, nickname, rating_key, seat_token, taunt, spectate } => {
            // Ya está sentado en esa sala con esta misma conexión (doble toque
            // en "Unirse", o un cliente que "salió" solo en pantalla): no hay
            // nada que hacer, solo confirmar. Antes chocaba con su propio apodo.
            // (Pero no si ya lo echaron: su conexión sigue apuntando a la sala.)
            if current_lobby.as_deref() == Some(lobby_id.as_str()) {
                let lobby = state.lobby_manager.get_lobby(&lobby_id).await;
                let sentado = lobby.as_ref()
                    .is_none_or(|l| l.players.iter().chain(&l.spectators).any(|p| p.id == player_id));
                if sentado {
                    if let Some(lobby) = lobby {
                        // En partida la confirmación llevaría a la pantalla de
                        // sala, encima del tablero.
                        if lobby.status != LobbyStatus::Playing {
                            state.send_to_player(&player_id, ServerMessage::JoinedLobby {
                                lobby_id: lobby_id.clone(),
                                player_id: player_id.to_string(),
                                spectator: lobby.is_spectator(&player_id),
                            }).await;
                            send_seat_token(state, &lobby, player_id).await;
                            send_lobby_update(state, &lobby_id).await;
                            send_chat_history(state, &lobby, player_id).await;
                        }
                    }
                    return;
                }
            }

            // Si lo echaron de esta sala, no vuelve a entrar (ni a mirar).
            if let Some(falta) = expulsado_de(state, &lobby_id, &nickname, rating_key.as_deref(), seat_token.as_deref()).await {
                let min = falta.as_secs().div_ceil(60);
                state.send_to_player(&player_id, Fail::new("kicked_wait", format!("Te echaron de esta sala. Podrás volver en {min} min."))
                    .with(serde_json::json!({ "min": min })).into()).await;
                return;
            }

            // ¿Vuelve alguien a su asiento? Entonces no "entra": lo recupera
            // con sus cartas. Pasar por join_lobby lo trataría como nuevo y le
            // borraría la mano.
            //
            // Con el SECRETO del asiento, no con el apodo: el apodo lo escribe
            // cualquiera, y exigir que el servidor ya hubiera notado la caída
            // dejaba fuera a quien volvía antes de que se enterase (2026-09-30:
            // ~100 s de reintentos rechazados con un socket muerto).
            if let Some(token) = seat_token.as_deref() {
                if let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await {
                    if let Some(old_id) = lobby.rebind_seat(token, player_id).filter(|o| *o != player_id) {
                        *current_lobby = Some(lobby_id.clone());
                        let resumed = lobby.game_state.as_ref()
                            .and_then(|g| g.players.iter().find(|p| p.id == player_id))
                            .map(|p| (
                                p.sets.iter().map(|s| set_to_info(s)).collect::<Vec<_>>(),
                                p.current_set_index,
                            ));
                        let names: Vec<String> = lobby.players.iter()
                            .map(|p| p.nickname.clone()).collect();
                        let (center, _, _) = snapshot(&lobby);
                        let nick = lobby.players.iter().find(|p| p.id == player_id)
                            .map(|p| p.nickname.clone()).unwrap_or_default();
                        let asiento = lobby.clone();
                        lobby.commit().await;

                        // La conexión vieja ya no es la buena. Se le avisa para
                        // que no intente volver (dos pestañas se quitarían el
                        // asiento sin parar) y se la saca del mapa.
                        state.send_to_player(&old_id, ServerMessage::SeatReplaced).await;
                        state.connections.write().await.remove(&old_id);
                        state.rec_rebind(&old_id, &player_id).await;
                        // Cuánto llevaba callada la conexión vieja: si el
                        // servidor ya la daba por muerta o la tenía por viva.
                        let vieja_callada_ms = state.last_seen.lock().ok()
                            .and_then(|v| v.get(&old_id).map(|t| t.elapsed().as_millis() as u64));
                        state.rec_line_player(&player_id, "conn", serde_json::json!({
                            "kind": "replaced", "vieja_callada_ms": vieja_callada_ms,
                        })).await;

                        tracing::info!("↩️ {} recuperó su asiento en {}", nick, lobby_id);
                        state.send_to_player(&player_id, ServerMessage::JoinedLobby {
                            lobby_id: lobby_id.clone(),
                            player_id: player_id.to_string(),
                            // Recupera su asiento, no entra a mirar.
                            spectator: false,
                        }).await;
                        send_seat_token(state, &asiento, player_id).await;
                        // El tablero entero tal y como está ahora: es lo que
                        // faltaba para poder reanudar una partida en curso.
                        if let Some((your_sets, current_set)) = resumed {
                            state.send_to_player(&player_id, ServerMessage::GameStart {
                                your_sets,
                                center_cards: center,
                                current_set,
                                players: names,
                            }).await;
                        }
                        // Su asiento ya la tenía; esto cubre a quien entró con
                        // una pestaña de antes del Elo y vuelve con la nueva.
                        remember_rating_key(state, &lobby_id, player_id, rating_key).await;
                        remember_taunt(state, &lobby_id, player_id, taunt).await;
                        send_lobby_update(&state, &lobby_id).await;
                        send_chat_history(state, &asiento, player_id).await;
                        return;
                    }
                }
            }

            // Con secreto pero sin asiento al que volver: el secreto no abrió
            // nada (el asiento ya se retiró tras la gracia, la sala es otra, o el
            // secreto es de otra sala). Hasta ahora esto pasaba sin dejar rastro y
            // el jugador solo veía un error o entraba a mirar: se apunta.
            if seat_token.is_some() {
                let motivo = match state.lobby_manager.get_lobby(&lobby_id).await {
                    None => "la sala ya no existe".to_string(),
                    Some(l) => {
                        let apodo = l.players.iter().find(|p| p.nickname == nickname);
                        format!(
                            "sala {:?}, {} sentados, apodo {}",
                            l.status, l.players.len(),
                            match apodo {
                                Some(p) if p.disconnected_at.is_some() => "ocupado por un asiento caído (en gracia)",
                                Some(_) => "ocupado por alguien conectado",
                                None => "libre (su asiento ya se retiró)",
                            },
                        )
                    }
                };
                tracing::warn!("🔑 {} volvió a {} con secreto pero no abrió ningún asiento: {}", nickname, lobby_id, motivo);
                state.rec_line_lobby(&lobby_id, "conn", serde_json::json!({
                    "kind": "rejoin_sin_asiento", "player": nickname, "motivo": motivo,
                })).await;
            }

            let live: std::collections::HashSet<Uuid> =
                state.connections.read().await.keys().copied().collect();
            let quien = nickname.clone();
            let con_secreto = seat_token.is_some();
            match state.lobby_manager.join_lobby_as(&lobby_id, player_id, nickname, &live, spectate).await {
                Ok((lobby, mirando)) => {
                    *current_lobby = Some(lobby_id.clone());
                    remember_rating_key(state, &lobby_id, player_id, rating_key).await;
                    remember_taunt(state, &lobby_id, player_id, taunt).await;

                    // Enviar confirmación al jugador que se unió
                    state.send_to_player(&player_id, ServerMessage::JoinedLobby {
                        lobby_id: lobby_id.clone(),
                        player_id: player_id.to_string(),
                        spectator: mirando,
                    }).await;
                    send_seat_token(state, &lobby, player_id).await;

                    // Quien entra a mirar necesita el tablero de una vez: a
                    // partir de ahí las difusiones y el reloj de la sala lo
                    // mantienen al día. Sin sets propios, porque no tiene; pero
                    // con la mano de todos (`spectator_state`) para poder
                    // mirar desde cualquiera.
                    if mirando && lobby.status == LobbyStatus::Playing {
                        send_spectator_start(state, &lobby, player_id).await;
                        spawn_spectator_feed(state, &lobby_id);   // por si no hubiera reloj
                    }

                    // Broadcast actualización a todos los jugadores del lobby
                    send_lobby_update(&state, &lobby_id).await;
                    send_chat_history(state, &lobby, player_id).await;
                    countdown_recheck(state, &lobby_id, "joined").await;
                }
                Err(e) => {
                    // El error solo lo veía el jugador: sin esto no quedaba
                    // constancia de por qué alguien "no podía volver a entrar".
                    tracing::warn!("🚫 {} no pudo entrar en {}: {} (con secreto: {})", quien, lobby_id, e, con_secreto);
                    state.rec_line_lobby(&lobby_id, "conn", serde_json::json!({
                        "kind": "join_error", "player": quien, "motivo": e.text, "con_secreto": con_secreto,
                    })).await;
                    state.send_to_player(&player_id, ServerMessage::from(e)).await;
                }
            }
        }

        ClientMessage::AddBot { difficulty } => {
            let Some(lobby_id) = current_lobby.clone() else { return };
            let Some(lobby) = state.lobby_manager.get_lobby(&lobby_id).await else { return };
            // Solo en la sala: meter un bot en mitad de una partida sería
            // repartirle cartas que ya están en manos de otros.
            if lobby.status == LobbyStatus::Playing || lobby.is_full() {
                state.send_to_player(&player_id, ServerMessage::error("no_bots_now", "No se pueden añadir bots ahora")).await;
                return;
            }
            if crate::bot::spawn_bot(state, &lobby_id, difficulty).await.is_some() {
                send_lobby_update(state, &lobby_id).await;
            }
        }

        ClientMessage::RemoveBot { player_id: bot } => {
            let Some(lobby_id) = current_lobby.clone() else { return };
            let Some(bot_id) = Uuid::parse_str(&bot).ok() else { return };
            let Some(lobby) = state.lobby_manager.get_lobby(&lobby_id).await else { return };
            if lobby.status == LobbyStatus::Playing {
                return;
            }
            // Solo bots: este mensaje no sirve para expulsar a personas.
            if !lobby.players.iter().any(|p| p.id == bot_id && p.is_bot) {
                return;
            }
            crate::bot::remove_bot(state, &lobby_id, bot_id).await;
            send_lobby_update(state, &lobby_id).await;
            countdown_recheck(state, &lobby_id, "left").await;
            // El hueco que deja el bot es para quien esperaba plaza.
            seat_waiting_spectators(state, &lobby_id).await;
        }

        ClientMessage::ListLobbies => {
            state.send_to_player(&player_id, lobby_list_msg(state).await).await;
        }

        ClientMessage::SetSpectator { spectate } => {
            let Some(lobby_id) = current_lobby.clone() else { return };
            let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await else { return };
            match lobby.set_spectator(&player_id, spectate) {
                Ok(false) => {}
                Ok(true) => {
                    let update = lobby_update_msg(state, &lobby);
                    let cuenta = lobby.countdown_sync();
                    lobby.commit().await;
                    // Quien se sienta (él, o quien esperaba el asiento que deja)
                    // estrena secreto; el que se va a mirar ya no tiene.
                    send_seat_tokens(state, &lobby_id).await;
                    state.broadcast_to_lobby(&lobby_id, update).await;
                    countdown_notify(state, &lobby_id, cuenta, if spectate { "left" } else { "joined" }).await;
                    retire_orphan_bots(state, &lobby_id).await;
                }
                Err(e) => {
                    state.send_to_player(&player_id, ServerMessage::from(e)).await;
                }
            }
        }

        ClientMessage::SetReady { ready } => {
            if let Some(ref lobby_id) = current_lobby {
                if let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await {
                    // Un SetReady tardío (el del bot que esperaba 400 ms, o
                    // una pestaña vieja) no significa nada con la partida en
                    // marcha: se ignora sin avisar a nadie.
                    if lobby.status == LobbyStatus::Playing {
                        return;
                    }
                    match lobby.set_player_ready(&player_id, ready) {
                        Ok(_) => {
                            // Con todos listos no se reparte aún: se abre la
                            // cuenta atrás (o se cancela si alguien se desmarcó).
                            let change = lobby.countdown_sync();

                            // Actualizar lobby en el manager
                            lobby.commit().await;

                            // Broadcast actualización a todos
                            send_lobby_update(&state, lobby_id).await;
                            countdown_notify(state, lobby_id, change, "not_ready").await;
                        }
                        Err(e) => {
                            state.send_to_player(&player_id, ServerMessage::from(e)).await;
                        }
                    }
                } else {
                    state.send_to_player(&player_id, ServerMessage::error("lobby_not_found", "Lobby no encontrado")).await;
                }
            } else {
                state.send_to_player(&player_id, ServerMessage::error("not_in_lobby", "No estás en un lobby")).await;
            }
        }

        ClientMessage::SwitchSet { set_index } => {
            if let Some(ref lobby_id) = *current_lobby {
                if let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await {
                    if set_index >= 6 {
                        state.send_to_player(&player_id, ServerMessage::error("bad_set_index", "Índice de set inválido (debe ser 0-5)")).await;
                        return;
                    }

                    let cards = {
                        let game_state = match lobby.game_state.as_mut() {
                            Some(gs) => gs,
                            None => {
                                state.send_to_player(&player_id, ServerMessage::error("game_not_started", "El juego no ha iniciado")).await;
                                return;
                            }
                        };

                        let player = match game_state.find_player_mut(&player_id) {
                            Some(p) => p,
                            None => {
                                state.send_to_player(&player_id, ServerMessage::error("player_not_found", "Jugador no encontrado")).await;
                                return;
                            }
                        };

                        // Debiendo una carta no se cambia de set: el hueco está
                        // en el set que dejas atrás y se te queda fuera de la
                        // vista, que es justo el lío del que venía el bloqueo.
                        // Lo único que puedes hacer mientras debes es coger.
                        if player.owes_card() {
                            return;
                        }

                        // Con el mismo helper que GameStart y SwapSuccess: el
                        // hueco tiene que viajar como `null`, no desaparecer.
                        player.current_set_index = set_index;
                        set_to_info(&player.sets[set_index])
                    };

                    lobby.save().await;

                    state.send_to_player(&player_id, ServerMessage::SetSwitched {
                        set_index,
                        cards,
                    }).await;
                } else {
                    state.send_to_player(&player_id, ServerMessage::error("lobby_not_found", "Lobby no encontrado")).await;
                }
            } else {
                state.send_to_player(&player_id, ServerMessage::error("not_in_game", "No estás en una partida")).await;
            }
        }

        ClientMessage::RequestVerification => {
            if let Some(ref lobby_id) = *current_lobby {
                if let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await {
                    let verification_data = {
                        let game_state = match lobby.game_state.as_mut() {
                            Some(gs) => gs,
                            None => {
                                state.send_to_player(&player_id, ServerMessage::error("game_not_started", "El juego no ha iniciado")).await;
                                return;
                            }
                        };

                        let player_idx = match game_state.players.iter().position(|p| p.id == player_id) {
                            Some(idx) => idx,
                            None => {
                                state.send_to_player(&player_id, ServerMessage::error("player_not_found", "Jugador no encontrado")).await;
                                return;
                            }
                        };

                        if game_state.players[player_idx].is_verifying {
                            state.send_to_player(&player_id, ServerMessage::error("already_verifying", "Ya estás verificando")).await;
                            return;
                        }

                        if game_state.players[player_idx].finished_position.is_some() {
                            state.send_to_player(&player_id, ServerMessage::error("already_finished", "Ya terminaste el juego")).await;
                            return;
                        }

                        game_state.players[player_idx].is_verifying = true;
                        let player_nickname = game_state.players[player_idx].nickname.clone();
                        let sets = game_state.players[player_idx].sets;

                        (player_nickname, sets)
                    };

                    let (player_nickname, sets) = verification_data;
                    let lobby_id_owned = lobby_id.clone();

                    lobby.save().await;

                    state.broadcast_to_lobby(&lobby_id_owned, ServerMessage::VerificationStarted {
                        player: player_nickname.clone(),
                    }).await;

                    // Tarea async para la verificación con delays
                    let state_clone = state.clone();
                    tokio::spawn(async move {
                        run_verification(state_clone, lobby_id_owned, player_id, player_nickname, sets).await;
                    });
                } else {
                    state.send_to_player(&player_id, ServerMessage::error("lobby_not_found", "Lobby no encontrado")).await;
                }
            } else {
                state.send_to_player(&player_id, ServerMessage::error("not_in_game", "No estás en una partida")).await;
            }
        }

        // ── Soltar una carta al centro sin coger nada a cambio ──
        // Deja un hueco en tu set. Hasta que lo tapes cogiendo otra carta no
        // puedes soltar más, ni intercambiar, ni mostrar sets: lo único que
        // puedes hacer es coger. Se comprueba aquí, no solo en el cliente.
        ClientMessage::DropCard { my_card_index } => {
            let lobby_id = match current_lobby.as_ref() {
                Some(id) => id.clone(),
                None => return,
            };
            if my_card_index >= 4 { return; }

            // En transacción: dos personas soltando en el mismo milisegundo se
            // pisaban (cada una leía una copia y la última en escribir borraba
            // la jugada de la otra).
            let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await else { return };
            if let Some(left) = lobby.stun_remaining(&player_id) {
                state.send_to_player(&player_id, ServerMessage::Stunned {
                    ms: left.as_millis() as u64,
                }).await;
                return;
            }

            // Igual que al coger: una jugada que no se puede hacer se contesta.
            // Quedarse callado se ve exactamente igual que un toque perdido, y
            // lo que hace el jugador entonces es volver a tocar.
            let result = {
                let Some(game_state) = lobby.game_state.as_mut() else { return };
                let Some(idx) = game_state.players.iter().position(|p| p.id == player_id) else { return };
                if qte_blocks(game_state, player_id, None) {
                    Err(("wait_fight", "Espera a que acabe tu pelea", "rule"))
                } else {
                    let player = &mut game_state.players[idx];
                    if player.is_verifying {
                        Err(("verifying", "Estás verificando tus pilas", "rule"))
                    } else if player.owes_card() {
                        Err(("owe_card", "Coge una carta del centro antes de soltar otra", "rule"))
                    } else {
                        let set_index = player.current_set_index;
                        match player.sets[set_index][my_card_index].take() {
                            // Ya no está donde creías: el cliente iba con una
                            // mano vieja, así que se deshace y no se dice nada.
                            None => Err(("empty_slot", "Ese hueco ya está vacío", "gone")),
                            Some(card) => {
                                player.owed_slot = Some((set_index, my_card_index));
                                player.owed_since = Some(Instant::now());
                                // Para saber luego si vuelve a coger justo ésta.
                                player.note_drop(card.clothing_type);
                                let movido = CardMove { kind: "drop", card_id: card.id, by: player.nickname.clone(), taunt: None };
                                game_state.center_cards.push(card);
                                Ok((set_index, set_to_info(&game_state.players[idx].sets[set_index]), movido))
                            }
                        }
                    }
                }
            };

            let (set_index, new_set, movido) = match result {
                Ok(v) => v,
                Err((code, reason, kind)) => {
                    state.send_to_player(&player_id, ServerMessage::swap_failed(code, reason, kind)).await;
                    // Soltar con deuda: el cliente cree que ya la saldó y el
                    // servidor no. Lo mismo que al coger sin deuda.
                    if code == "owe_card" {
                        if let Some(gs) = lobby.game_state.as_ref() {
                            resync_hand(state, player_id, gs, "drop_con_deuda").await;
                        }
                    }
                    return;
                }
            };
            let (new_center, players_progress, mirones) = snapshot(&lobby);
            // `save` y no `commit`: los avisos salen con la sala aún cogida, para
            // que lleguen en el mismo orden en que cambió el estado.
            lobby.save().await;

            state.send_to_player(&player_id, ServerMessage::SwapSuccess {
                set_index,
                your_new_set: Some(new_set),
                center_cards: new_center.clone(),
            }).await;
            state.send_to_player(&player_id, ServerMessage::DebtStarted {
                ms: DEBT_DEADLINE.as_millis() as u64,
            }).await;
            state.broadcast_to_lobby(&lobby_id, ServerMessage::GameUpdate {
                center_cards: new_center,
                players_progress,
                spectators: mirones,
                moved: Some(movido),
            }).await;

            tokio::spawn(run_debt_deadline(state.clone(), lobby_id, player_id));
        }

        // ── Coger una carta del centro para tapar el hueco ──
        // Aquí es donde se pelea: si dos jugadores van a por la misma carta
        // con menos de CONFLICT_WINDOW de diferencia, se resuelve a clicks.
        ClientMessage::TakeCard { card_id } => {
            let lobby_id = match current_lobby.as_ref() {
                Some(id) => id.clone(),
                None => return,
            };

            let Some(lobby) = state.lobby_manager.get_lobby(&lobby_id).await else { return };
            if let Some(left) = lobby.stun_remaining(&player_id) {
                state.send_to_player(&player_id, ServerMessage::Stunned {
                    ms: left.as_millis() as u64,
                }).await;
                return;
            }

            // Cada salida de aquí contesta algo. Callarse es lo que dejaba al
            // jugador mirando cómo la carta que había elegido se esfumaba sin
            // pelea ni aviso: al llegar su mensaje otro ya se la había llevado,
            // el servidor no la encontraba en el centro y no hacía nada.
            // La pelea solo salta si los dos van a por ella dentro de los 300 ms
            // de `CONFLICT_WINDOW`; fuera de esa ventana no hay pelea que valga,
            // pero sigue haciendo falta decirlo.
            let nickname = {
                let Some(game_state) = lobby.game_state.as_ref() else { return };
                if qte_blocks(game_state, player_id, Some(card_id)) {
                    state.send_to_player(&player_id, gone_msg(&state, &lobby_id, card_id, player_id, "card_fought", "Esa carta se está peleando")).await;
                    return;
                }
                if !game_state.center_cards.iter().any(|c| c.id == card_id) {
                    // Se la llevó otro antes de que pudieras verlo: los dos la visteis
                    // libre, así que es una pelea y no una carta perdida.
                    let es_bot = lobby.players.iter().any(|p| p.id == player_id && p.is_bot);
                    let tardia = game_state.players.iter()
                        .find(|p| p.id == player_id && p.owes_card())
                        .and_then(|p| pelea_tardia_rival(&state, &lobby_id, card_id, player_id, es_bot, game_state)
                            .map(|r| (p.nickname.clone(), r)));
                    if let Some((yo, (rival, rival_nick, desde_ms))) = tardia {
                        pelea_tardia(&state, &lobby_id, card_id,
                            QtePlayerData { player_id, nickname: yo },
                            QtePlayerData { player_id: rival, nickname: rival_nick }, desde_ms).await;
                        return;
                    }
                    state.send_to_player(&player_id, gone_msg(&state, &lobby_id, card_id, player_id, "card_gone", "Esa carta ya no está")).await;
                    return;
                }
                let Some(p) = game_state.players.iter().find(|p| p.id == player_id) else { return };
                // Solo se coge para tapar un hueco: sin deuda no hay nada que
                // rellenar, y sin intercambio 1↔1 no hay otra forma de coger.
                if !p.owes_card() {
                    state.send_to_player(&player_id,
                        ServerMessage::swap_failed("no_debt", "Suelta una carta antes de coger otra", "rule")).await;
                    // Quien intenta coger cree deber una carta y el servidor
                    // dice que no: lo que ve no es lo que hay. Se le manda su
                    // mano verdadera. Sin esto se quedaba así hasta que otra
                    // cosa (un reenvío por un abandono) lo arreglara: un bot
                    // estuvo 6 minutos pidiendo cartas sin soltar nada.
                    resync_hand(state, player_id, game_state, "take_sin_deuda").await;
                    return;
                }
                p.nickname.clone()
            };

            let rival = {
                let mut intents = state.take_intents.write().await;
                let per_card = intents.entry(lobby_id.clone()).or_default();
                let rival = per_card.get(&card_id).and_then(|other| {
                    (other.player_id != player_id && other.timestamp.elapsed() < CONFLICT_WINDOW)
                        .then(|| other.clone())
                });
                if rival.is_some() {
                    per_card.remove(&card_id);
                } else {
                    per_card.insert(card_id, TakeIntent {
                        player_id,
                        nickname: nickname.clone(),
                        timestamp: Instant::now(),
                    });
                }
                rival
            };

            match rival {
                Some(other) => {
                    let me = QtePlayerData { player_id, nickname: nickname.clone() };
                    let them = QtePlayerData { player_id: other.player_id, nickname: other.nickname };

                    if let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await {
                        if let Some(gs) = lobby.game_state.as_mut() {
                            // Se añade, no se sustituye: con cuatro jugadores
                            // puede haber dos peleas a la vez y antes la segunda
                            // borraba la primera.
                            // Peleando no se puede jugar: se para el reloj de
                            // la racha de los dos, o pelear te costaría el
                            // combo por no poder tocar nada.
                            for id in [me.player_id, them.player_id] {
                                if let Some(p) = gs.find_player_mut(&id) { p.freeze_combo(); }
                            }
                            gs.active_qtes.retain(|q| q.card_id != card_id);
                            gs.active_qtes.push(crate::game::QteState {
                                participants: vec![
                                    (me.player_id, me.nickname.clone()),
                                    (them.player_id, them.nickname.clone()),
                                ],
                                card_id,
                                clicks: std::collections::HashMap::new(),
                                conceded_by: None,
                            });
                        }
                        lobby.commit().await;
                    }

                    state.broadcast_to_lobby(&lobby_id, ServerMessage::SwapConflict {
                        players: vec![me.nickname.clone(), them.nickname.clone()],
                        card_id,
                        qte_duration: QTE_MS,
                    }).await;

                    let state_clone = state.clone();
                    tokio::spawn(async move {
                        run_qte(state_clone, lobby_id, card_id, me, them).await;
                    });
                }
                None => {
                    // Sin rival de momento: se espera la ventana por si aparece.
                    let state_clone = state.clone();
                    tokio::spawn(async move {
                        sleep(CONFLICT_WINDOW).await;
                        execute_delayed_take(state_clone, lobby_id, card_id, player_id).await;
                    });
                }
            }
        }


        ClientMessage::FlipSet { set_index } => {
            if let Some(ref lobby_id) = *current_lobby {
                if let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await {
                    if set_index >= 6 {
                        state.send_to_player(&player_id, ServerMessage::error("bad_set_index", "Índice de set inválido (debe ser 0-5)")).await;
                        return;
                    }

                    let flip_data = {
                        let game_state = match lobby.game_state.as_mut() {
                            Some(gs) => gs,
                            None => {
                                state.send_to_player(&player_id, ServerMessage::error("game_not_started", "El juego no ha iniciado")).await;
                                return;
                            }
                        };

                        let player_idx = match game_state.players.iter().position(|p| p.id == player_id) {
                            Some(idx) => idx,
                            None => {
                                state.send_to_player(&player_id, ServerMessage::error("player_not_found", "Jugador no encontrado")).await;
                                return;
                            }
                        };

                        // Con una carta a deber no se muestra nada: el set
                        // tiene un hueco y no puede estar completo.
                        if game_state.players[player_idx].owes_card() {
                            return;
                        }

                        // Alternar el estado del set. A propósito NO se mira si está completo:
                        // revelar es decisión del jugador, y equivocarse es parte del juego (lo
                        // castiga la verificación, que sí mira las cartas).
                        let new_flipped = !game_state.players[player_idx].flipped_sets[set_index];
                        game_state.players[player_idx].flipped_sets[set_index] = new_flipped;

                        let player_nickname = game_state.players[player_idx].nickname.clone();

                        // Si está volteado: enviar la primera carta; si no: lista vacía
                        let cards: Vec<CardInfo> = if new_flipped {
                            game_state.players[player_idx].sets[set_index][0]
                                .map(|c| vec![CardInfo::from(c)])
                                .unwrap_or_default()
                        } else {
                            vec![]
                        };

                        (player_nickname, cards)
                    };

                    let (player_nickname, cards) = flip_data;
                    let lobby_id_owned = lobby_id.clone();

                    lobby.save().await;

                    state.broadcast_to_lobby(&lobby_id_owned, ServerMessage::SetFlipped {
                        player: player_nickname,
                        set_index,
                        cards,
                    }).await;
                } else {
                    state.send_to_player(&player_id, ServerMessage::error("lobby_not_found", "Lobby no encontrado")).await;
                }
            } else {
                state.send_to_player(&player_id, ServerMessage::error("not_in_game", "No estás en una partida")).await;
            }
        }

        ClientMessage::QteClick => {
            let Some(ref lobby_id) = *current_lobby else { return };
            // `mutate` y no `get_lobby` + `update_lobby`: esto llega cada pocas
            // decenas de milisegundos mientras alguien machaca, y volcar una
            // copia entera de la sala borraba lo que hubiera escrito otro
            // mensaje entre medias. Así se perdían las rendiciones.
            state.lobby_manager.mutate(lobby_id, |lobby| {
                let Some(gs) = lobby.game_state.as_mut() else { return };
                // El click va a LA pelea de quien lo manda, no a la única que
                // hubiera guardada. Con dos peleas a la vez, buscar "la pelea
                // activa" hacía que los clicks de una de las dos parejas no
                // contaran absolutamente nada.
                let mia = gs.active_qtes.iter_mut()
                    .find(|q| q.participants.iter().any(|(id, _)| *id == player_id));
                if let Some(qte) = mia {
                    *qte.clicks.entry(player_id).or_insert(0) += 1;
                }
            }).await;
        }

        // ── Soltar el frenesí ──
        //
        // Bloquea 2 s a todo el mundo, salvo a quien tenga el suyo cargado: a
        // ése se le gasta el suyo y se queda libre. Por eso llegar a x5 no es
        // solo un premio, es también un seguro — y guardarlo o gastarlo es una
        // decisión de verdad, porque soltarlo cuesta la racha entera.
        ClientMessage::Frenzy => {
            let Some(ref lobby_id) = *current_lobby else { return };
            let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await else { return };

            let resultado = {
                let Some(gs) = lobby.game_state.as_mut() else { return };
                let Some(yo) = gs.players.iter().position(|p| p.id == player_id) else { return };
                if !gs.players[yo].spend_frenzy() {
                    None
                } else {
                    let nombre = gs.players[yo].nickname.clone();
                    let mut pararon = Vec::new();
                    let mut bloqueados = Vec::new();
                    for i in 0..gs.players.len() {
                        if i == yo || gs.players[i].finished_position.is_some() { continue; }
                        if gs.players[i].spend_frenzy() {
                            pararon.push((gs.players[i].id, gs.players[i].nickname.clone()));
                        } else {
                            bloqueados.push((gs.players[i].id, gs.players[i].nickname.clone()));
                        }
                    }
                    Some((nombre, pararon, bloqueados))
                }
            };

            let Some((nombre, pararon, bloqueados)) = resultado else {
                state.send_to_player(&player_id, ServerMessage::error("no_frenzy", "No tienes frenesí")).await;
                return;
            };

            for (id, _) in &bloqueados {
                lobby.stun_player_for(id, FRENZY_STUN);
            }

            // Quien lo soltó y quienes lo pararon se quedan sin racha: hay que
            // decírselo o el multiplicador se les queda pintado en pantalla.
            let mut avisos = Vec::new();
            if let Some(gs) = lobby.game_state.as_ref() {
                for id in std::iter::once(&player_id).chain(pararon.iter().map(|(id, _)| id)) {
                    if let Some(p) = gs.players.iter().find(|p| p.id == *id) {
                        avisos.push((*id, combo_update_for(p, 0)));
                    }
                }
            }
            lobby.save().await;

            for (id, msg) in avisos {
                state.send_to_player(&id, msg).await;
            }
            for (id, _) in &bloqueados {
                state.send_to_player(id, ServerMessage::Stunned {
                    ms: FRENZY_STUN.as_millis() as u64,
                }).await;
            }
            state.broadcast_to_lobby(lobby_id, ServerMessage::FrenzyFired {
                player: nombre,
                countered: pararon.into_iter().map(|(_, n)| n).collect(),
                stunned: bloqueados.into_iter().map(|(_, n)| n).collect(),
            }).await;
        }

        // ── Ceder la carta que se está peleando ──
        //
        // Una pelea dura 3 s a base de machacar la pantalla. Cuando ya se ve
        // que la pierdes, esos 3 s no deciden nada: solo te tienen ocupado.
        // Esto la termina ya, el otro se lleva la carta, y tú vuelves a jugar.
        //
        // Se busca LA pelea de quien lo manda, igual que hace `QteClick`: con
        // dos peleas a la vez, coger "la pelea activa" mandaba la rendición a
        // la pareja equivocada.
        ClientMessage::GiveUpCard => {
            let Some(ref lobby_id) = *current_lobby else { return };
            let cedida = state.lobby_manager.mutate(lobby_id, |lobby| {
                let Some(gs) = lobby.game_state.as_mut() else { return false };
                let mia = gs.active_qtes.iter_mut()
                    .find(|q| q.participants.iter().any(|(id, _)| *id == player_id));
                match mia {
                    Some(qte) if qte.conceded_by.is_none() => {
                        qte.conceded_by = Some(player_id);
                        true
                    }
                    _ => false,
                }
            }).await.unwrap_or(false);
            if cedida {
                tracing::info!("🏳️ {} cede la carta en {}", player_id, lobby_id);
            }
        }

        // ── Encuesta por alguien que se cayó ──
        //
        // Un No cancela la partida en el acto; un Sí solo se apunta (la cierra
        // `run_vote`). Quien no vota, o vota en una encuesta que no es suya, no
        // cambia nada.
        ClientMessage::WaitPollVote { nickname, keep_waiting } => {
            let Some(lobby_id) = current_lobby.clone() else { return };
            let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await else { return };
            let votante = lobby.players.iter()
                .find(|p| p.id == player_id)
                .map(|p| p.nickname.clone())
                .unwrap_or_default();
            match lobby.votar(&player_id, &nickname, keep_waiting) {
                Some(Voto::Si) => {
                    lobby.commit().await;
                    state.rec_line_lobby(&lobby_id, "conn", serde_json::json!({
                        "kind": "voto", "player": nickname, "votante": votante, "seguir": true,
                    })).await;
                }
                Some(Voto::Cancelar) => {
                    lobby.commit().await;
                    tracing::info!("🗳️ {} no quiere seguir esperando a {} en {}: se cancela", votante, nickname, lobby_id);
                    state.rec_line_lobby(&lobby_id, "conn", serde_json::json!({
                        "kind": "encuesta_fin", "player": nickname, "result": "cancelar", "votante": votante,
                    })).await;
                    state.broadcast_to_lobby(&lobby_id, ServerMessage::WaitPollClosed {
                        nickname: nickname.clone(),
                        result: "cancelar".to_string(),
                    }).await;
                    cancel_match(state, &lobby_id, &nickname).await;
                }
                None => {}
            }
        }

        // ── Votación para echar a alguien de la sala de espera ──
        //
        // La abre solo quien lleva más tiempo sentado (`start_kick` lo valida) y
        // la cierra `run_kick_poll`, o el voto que la completa o la tumba. Nada
        // de esto se graba: la sala de espera no se graba.
        ClientMessage::StartKick { target } => {
            let Some(lobby_id) = current_lobby.clone() else { return };
            let Ok(target) = Uuid::parse_str(&target) else { return };
            let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await else { return };
            match lobby.start_kick(player_id, target) {
                Err(message) => {
                    state.send_to_player(&player_id, ServerMessage::from(message)).await;
                }
                Ok(Some(fin)) => {
                    lobby.commit().await;
                    announce_kick(state, &lobby_id, fin).await;
                }
                Ok(None) => {
                    // Se avisa dentro de la transacción: así la apertura llega
                    // antes que cualquier voto o cierre posterior.
                    let msg = kick_poll_msg(&lobby);
                    lobby.save().await;
                    if let Some(msg) = msg {
                        state.broadcast_to_lobby(&lobby_id, msg).await;
                    }
                    tokio::spawn(run_kick_poll(state.clone(), lobby_id.clone()));
                }
            }
        }

        ClientMessage::KickVote { yes } => {
            let Some(lobby_id) = current_lobby.clone() else { return };
            let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await else { return };
            match lobby.kick_vote(&player_id, yes) {
                None => {}
                Some(Some(fin)) => {
                    lobby.commit().await;
                    announce_kick(state, &lobby_id, fin).await;
                }
                Some(None) => {
                    let msg = kick_poll_msg(&lobby);
                    lobby.save().await;
                    if let Some(msg) = msg {
                        state.broadcast_to_lobby(&lobby_id, msg).await;
                    }
                }
            }
        }

        // ── Chat de la sala de espera ──
        //
        // Solo con la sala en espera y para quien esté sentado (los bots no
        // hablan, y un mirón ni llega aquí: lo corta el guardia de arriba).
        // Se guarda en la sala (`push_chat`) y se difunde. Nada de esto se graba.
        ClientMessage::Chat { text } => {
            let Some(lobby_id) = current_lobby.as_deref() else { return };
            // Un mensaje vacío o que se queda en nada tras limpiarlo no es un
            // error que contar: se ignora.
            let Some(text) = crate::chat::clean(&text) else { return };

            // Límite de ritmo, fuera del await: el candado no puede cruzarlo.
            let demasiado_deprisa = {
                let mut ultimo = state.chat_last.lock().unwrap_or_else(|e| e.into_inner());
                let ahora = Instant::now();
                let rapido = ultimo.get(&player_id)
                    .is_some_and(|t| ahora.duration_since(*t) < crate::chat::MIN_GAP);
                if !rapido { ultimo.insert(player_id, ahora); }
                rapido
            };
            if demasiado_deprisa {
                state.send_to_player(&player_id, ServerMessage::error("chat_slow", "Más despacio: espera un momento antes de escribir otra vez.")).await;
                return;
            }

            let linea = state.lobby_manager.mutate(lobby_id, |lobby| {
                if lobby.status == LobbyStatus::Playing {
                    return Err(Fail::new("chat_in_game", "El chat es de la sala de espera: durante la partida no se puede escribir."));
                }
                // Quien espera plaza (la mesa estaba llena) también escribe.
                let Some(p) = lobby.players.iter().chain(&lobby.spectators)
                    .find(|p| p.id == player_id && !p.is_bot)
                else {
                    return Err(Fail::new("chat_not_in_room", "Solo quien está en la sala puede escribir."));
                };
                let linea = crate::game::ChatLine {
                    from: p.nickname.clone(),
                    text,
                    at: crate::record::now_ms(),
                };
                lobby.push_chat(linea.clone());
                Ok(linea)
            }).await;
            match linea {
                Some(Ok(l)) => {
                    state.broadcast_to_lobby(lobby_id, ServerMessage::Chat {
                        from: l.from, text: l.text, at: l.at,
                    }).await;
                }
                Some(Err(motivo)) => {
                    state.send_to_player(&player_id, ServerMessage::from(motivo)).await;
                }
                None => {}
            }
        }

        ClientMessage::ClientNote { kind, detail } => {
            // Ya quedó grabada arriba. Del `state` además se aprovecha para
            // comparar el tablero del cliente con el del servidor.
            if kind == "state" {
                if let Some(lobby_id) = current_lobby.as_deref() {
                    check_desync(state, player_id, lobby_id, &detail).await;
                }
            }
        }

        ClientMessage::Ping { rtt_ms } => {
            // El cliente es el único que puede medir su ida y vuelta, así que
            // manda la medida anterior pegada al siguiente ping.
            if let Some(rtt) = rtt_ms {
                if let Ok(mut m) = state.rtts.lock() { m.insert(player_id, rtt); }
                state.rec_ping(&player_id, rtt).await;
            }
            state.send_to_player(&player_id, ServerMessage::Pong).await;
        }
    }
}

/// Ejecuta la verificación con delays de 1s entre sets
async fn run_verification(
    state: AppState,
    lobby_id: String,
    player_id: Uuid,
    player_nickname: String,
    sets: [[Option<Card>; 4]; 6],
) {
    let mut failed_sets: Vec<usize> = Vec::new();

    for set_idx in 0..6 {
        sleep(Duration::from_millis(1000)).await;

        let set = sets[set_idx];
        let is_valid = crate::game::models::set_completo(&set);
        let cards: Vec<CardInfo> = set.iter().filter_map(|slot| slot.map(CardInfo::from)).collect();

        state.broadcast_to_lobby(&lobby_id, ServerMessage::SetVerificationResult {
            player: player_nickname.clone(),
            set_index: set_idx,
            is_valid,
            cards,
        }).await;

        if !is_valid {
            failed_sets.push(set_idx);
        }
    }

    if failed_sets.is_empty() {
        // Todos los sets son correctos → asignar posición
        if let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await {
            if let Some(game_state) = lobby.game_state.as_mut() {
                let position = game_state.rankings.len() as u8 + 1;

                if let Some(player) = game_state.find_player_mut(&player_id) {
                    player.is_verifying = false;
                    player.finished_position = Some(position);
                }
                game_state.rankings.push(player_id);

                let rankings_snapshot: Vec<(Uuid, String, u32, u32, u32)> = game_state.rankings.iter()
                    .filter_map(|pid| {
                        game_state.players.iter().find(|p| p.id == *pid)
                            .map(|p| (*pid, p.nickname.clone(), p.combo_points, p.best_combo,
                                      p.best_mult_x100))
                    })
                    .collect();
                // Con la regla de siempre, o porque ya no queda ninguna persona por terminar.
                let game_over = lobby.partida_terminada();

                // El Elo se liquida aquí, con el estado aún vivo: hace falta
                // saber también cómo iban quienes no terminaron.
                let elo = if game_over { state.ratings.settle(&lobby.final_seats()) } else { Vec::new() };
                for c in &elo {
                    tracing::info!("🏆 {} {:?}: {} → {}", c.nickname, c.pool, c.before, c.after);
                }

                lobby.commit().await;

                state.broadcast_to_lobby(&lobby_id, ServerMessage::VerificationSuccess {
                    player: player_nickname,
                    position,
                }).await;

                if game_over {
                    // El combo suma *encima* del puesto, no lo sustituye: ganar
                    // la carrera sigue siendo lo que más puntúa, y la racha es
                    // el premio por jugarla deprisa.
                    let rankings: Vec<RankingEntry> = rankings_snapshot.iter().enumerate()
                        .map(|(idx, (_, nickname, combo_points, best_combo, best_mult))| RankingEntry {
                            position: idx as u8 + 1,
                            nickname: nickname.clone(),
                            points: calculate_points(idx as u8 + 1) + combo_points,
                            combo_points: *combo_points,
                            best_combo: *best_combo,
                            best_mult_x100: *best_mult,
                        })
                        .collect();

                    state.broadcast_to_lobby(&lobby_id, ServerMessage::GameOver {
                        rankings,
                        elo,
                    }).await;

                    // Cerrar la grabación AQUÍ: el `GameOver` de arriba ya
                    // guardó el fotograma final mientras el estado existía, y
                    // tres líneas más abajo se destruye.
                    state.rec_close(&lobby_id, "game_over").await;

                    // Resetear lobby para siguiente ronda
                    if let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await {
                        lobby.game_state = None;
                        lobby.status = LobbyStatus::Waiting;
                        for player in lobby.players.iter_mut() {
                            player.is_ready = false;
                        }
                        // Quien estaba mirando se sienta a la mesa: la sala ya
                        // no juega, así que seguir de mirón no significaría
                        // nada. Los que no quepan se quedan en la sala
                        // esperando plaza, no salen.
                        lobby.promote_spectators();
                        // Después de `settle`: el Elo que se enseña ya es el nuevo.
                        let update = lobby_update_msg(&state, &lobby);
                        lobby.commit().await;
                        // Limpiar intents de swap del lobby terminado
                        state.take_intents.write().await.remove(&lobby_id);
                        state.broadcast_to_lobby(&lobby_id, update).await;
                        broadcast_chat_history(&state, &lobby_id).await;
                        send_seat_tokens(&state, &lobby_id).await;
                    }
                }
            }
        }
    } else {
        // Verificación fallida → limpiar estado y desoltear sets incorrectos
        if let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await {
            if let Some(game_state) = lobby.game_state.as_mut() {
                if let Some(player) = game_state.find_player_mut(&player_id) {
                    player.is_verifying = false;
                    // Desoltear los sets fallidos para que el jugador deba re-voltearlos
                    for &set_idx in &failed_sets {
                        player.flipped_sets[set_idx] = false;
                    }
                }
            }
            lobby.commit().await;
        }

        // Broadcast desoltear cada set fallido
        for &set_idx in &failed_sets {
            state.broadcast_to_lobby(&lobby_id, ServerMessage::SetFlipped {
                player: player_nickname.clone(),
                set_index: set_idx,
                cards: vec![],  // Vacío = desolteado
            }).await;
        }

        state.broadcast_to_lobby(&lobby_id, ServerMessage::VerificationFailed {
            player: player_nickname,
            failed_sets,
        }).await;
    }
}

/// Coge la carta una vez pasada la ventana de conflicto, si sigue disponible.
async fn execute_delayed_take(
    state: AppState,
    lobby_id: String,
    card_id: u32,
    player_id: Uuid,
) {
    {
        // Si el intent ya no es nuestro, es que se convirtió en pelea.
        let mut intents = state.take_intents.write().await;
        let mine = intents.get(&lobby_id)
            .and_then(|m| m.get(&card_id))
            .map(|i| i.player_id == player_id)
            .unwrap_or(false);
        if !mine { return; }
        if let Some(m) = intents.get_mut(&lobby_id) { m.remove(&card_id); }
    }

    let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await else { return };
    let (taken, combo_msg) = {
        let Some(game_state) = lobby.game_state.as_mut() else { return };
        if qte_blocks(game_state, player_id, Some(card_id)) { return; }
        let taken = take_card_into_slot(game_state, player_id, card_id);
        // Coger una carta mantiene el ritmo; si además cierra un set, suma más.
        let combo_msg = match &taken {
            Some((_, _, completed, gain)) =>
                award_combo(game_state, &player_id, *gain, *completed),
            None => None,
        };
        (taken, combo_msg)
    };

    let Some((set_index, new_set, _completed, _gain)) = taken else {
        // Otro se la llevó mientras esperábamos: se sigue debiendo una.
        state.send_to_player(&player_id, gone_msg(&state, &lobby_id, card_id, player_id, "card_gone", "Esa carta ya no está")).await;
        return;
    };

    note_take(&state, &lobby, &lobby_id, card_id, player_id, false);
    let movido = movimiento(&lobby, "take", card_id, player_id);
    // snapshot() después de award_combo, para que `on_fire` salga ya actualizado.
    let (new_center, players_progress, mirones) = snapshot(&lobby);
    // Los avisos salen con la sala aún cogida (ver `LobbyTxn::save`).
    lobby.save().await;

    state.send_to_player(&player_id, ServerMessage::SwapSuccess {
        set_index,
        your_new_set: Some(new_set),
        center_cards: new_center.clone(),
    }).await;
    if let Some(msg) = combo_msg {
        state.send_to_player(&player_id, msg).await;
    }
    state.broadcast_to_lobby(&lobby_id, ServerMessage::GameUpdate {
        center_cards: new_center,
        players_progress,
        spectators: mirones,
        moved: movido,
    }).await;
}

/// El `moved` de un `GameUpdate`: quién movió la carta (y su burla si se la llevó).
fn movimiento(lobby: &crate::game::Lobby, kind: &'static str, card_id: u32, player_id: Uuid) -> Option<CardMove> {
    let p = lobby.players.iter().find(|p| p.id == player_id)?;
    let taunt = if kind == "drop" { None } else { p.taunt.clone() };
    Some(CardMove { kind, card_id, by: p.nickname.clone(), taunt })
}

/// Apunta que `player_id` acaba de coger `card_id` (con su burla, si tiene).
fn note_take(state: &AppState, lobby: &crate::game::Lobby, lobby_id: &str, card_id: u32, player_id: Uuid, de_pelea: bool) {
    let Some(p) = lobby.players.iter().find(|p| p.id == player_id) else { return };
    if let Ok(mut r) = state.recent_takes.lock() {
        r.record(lobby_id, card_id, crate::taunts::Taken {
            by: player_id,
            nickname: p.nickname.clone(),
            taunt: p.taunt.clone(),
            at: Instant::now(),
            de_pelea,
        });
    }
}

/// Si `me` pide una carta que ya no está y no pudo ver que se la llevaban
/// (`no_pudo_verlo`), quién la tiene: `(id, apodo, ms desde que la cogió)`.
/// Solo vale una cogida normal, que la carta siga en su mano y que nadie esté
/// peleando ni verificando: lo demás es una carta perdida de verdad.
fn pelea_tardia_rival(
    state: &AppState,
    lobby_id: &str,
    card_id: u32,
    me: Uuid,
    es_bot: bool,
    gs: &crate::game::models::GameState,
) -> Option<(Uuid, String, u64)> {
    let (by, at, de_pelea) = state.recent_takes.lock().ok()?.quien(lobby_id, card_id)?;
    if by == me || de_pelea {
        return None;
    }
    let desde = at.elapsed();
    if !no_pudo_verlo(es_bot, desde) {
        return None;
    }
    let dueno = gs.players.iter().find(|p| p.id == by)?;
    if dueno.is_verifying || dueno.owed_slot.is_some()
        || gs.qte_of_player(&by).is_some() || gs.qte_of_player(&me).is_some() || gs.qte_for_card(card_id).is_some()
        || !dueno.sets.iter().flatten().any(|c| c.map(|c| c.id) == Some(card_id))
    {
        return None;
    }
    Some((by, dueno.nickname.clone(), desde.as_millis() as u64))
}

/// La pelea tardía: la carta sale de la mano de quien la cogió (vuelve a
/// deberla), vuelve al centro y empieza la pelea de siempre (`run_qte`).
async fn pelea_tardia(state: &AppState, lobby_id: &str, card_id: u32, me: QtePlayerData, them: QtePlayerData, desde_ms: u64) {
    let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await else { return };
    let (your_sets, center_cards) = {
        let Some(gs) = lobby.game_state.as_mut() else { return };
        // Otra vez, ya con la sala cogida: entre medias pudo cambiar.
        if gs.qte_for_card(card_id).is_some() || gs.qte_of_player(&me.player_id).is_some() || gs.qte_of_player(&them.player_id).is_some() {
            return;
        }
        let Some(p) = gs.find_player_mut(&them.player_id) else { return };
        if p.owed_slot.is_some() || p.is_verifying {
            return;
        }
        let hueco = (0..6).flat_map(|s| (0..4).map(move |c| (s, c)))
            .find(|&(s, c)| p.sets[s][c].map(|x| x.id) == Some(card_id));
        let Some((s, c)) = hueco else { return };
        let Some(card) = p.sets[s][c].take() else { return };
        p.owed_slot = Some((s, c));
        p.owed_since = Some(Instant::now());
        gs.center_cards.push(card);
        for id in [me.player_id, them.player_id] {
            if let Some(p) = gs.find_player_mut(&id) { p.freeze_combo(); }
        }
        gs.active_qtes.retain(|q| q.card_id != card_id);
        gs.active_qtes.push(crate::game::QteState {
            participants: vec![
                (me.player_id, me.nickname.clone()),
                (them.player_id, them.nickname.clone()),
            ],
            card_id,
            clicks: std::collections::HashMap::new(),
            conceded_by: None,
        });
        let p = gs.players.iter().find(|p| p.id == them.player_id).expect("está, se acaba de tocar");
        (p.sets.iter().map(|s| set_to_info(s)).collect::<Vec<_>>(),
         gs.center_cards.iter().map(|&c| CardInfo::from(c)).collect::<Vec<_>>())
    };
    lobby.commit().await;

    let rtt = state.rtts.lock().ok().and_then(|m| m.get(&me.player_id).copied());
    tracing::info!("⚔️ pelea tardía por {}: {} la pidió {} ms después de que {} la cogiera (ping {:?})",
        card_id, me.nickname, desde_ms, them.nickname, rtt);
    state.rec_line_lobby(lobby_id, "conn", serde_json::json!({
        "kind": "pelea_tardia", "card": card_id, "pide": me.nickname, "tenia": them.nickname,
        "desde_ms": desde_ms, "ping": rtt,
    })).await;
    state.broadcast_to_lobby(lobby_id, ServerMessage::SwapConflict {
        players: vec![me.nickname.clone(), them.nickname.clone()],
        card_id,
        qte_duration: QTE_MS,
    }).await;
    // Quien la tenía: su mano con el hueco otra vez.
    state.send_to_player(&them.player_id, ServerMessage::SetsResynced { your_sets, center_cards }).await;
    tokio::spawn(run_debt_deadline(state.clone(), lobby_id.to_string(), them.player_id));
    tokio::spawn(run_qte(state.clone(), lobby_id.to_string(), card_id, me, them));
}

/// El `swap_failed` de "la carta ya no está": con la burla del ladrón si la
/// cogió hace menos de 500 ms y tiene una configurada.
fn gone_msg(state: &AppState, lobby_id: &str, card_id: u32, victim: Uuid, code: &'static str, reason: &str) -> ServerMessage {
    let hit = state.recent_takes.lock().ok()
        .and_then(|r| r.taunt_for(lobby_id, card_id, victim, Instant::now()));
    let (taunt, by) = match hit { Some((t, b)) => (Some(t), Some(b)), None => (None, None) };
    ServerMessage::SwapFailed { reason: reason.to_string(), kind: "gone".to_string(), code: Some(code.to_string()), taunt, by }
}

/// Guarda la burla del jugador, si es una del catálogo.
async fn remember_taunt(state: &AppState, lobby_id: &str, player_id: Uuid, taunt: Option<String>) {
    let Some(taunt) = crate::taunts::valid(taunt) else { return };
    let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await else { return };
    {
        let l: &mut crate::game::Lobby = &mut lobby;
        if let Some(p) = l.players.iter_mut().chain(l.spectators.iter_mut()).find(|p| p.id == player_id) {
            p.taunt = Some(taunt);
        }
    }
    lobby.commit().await;
}

/// Borra los intentos de coger carta que tuviera ese jugador pendientes.
///
/// Un intento vive 300 ms y es lo que convierte en pelea que otro vaya a por la
/// misma carta. Si mientras tanto la deuda del jugador se salda por otro camino
/// —el plazo de 3 s, por ejemplo—, el intento se queda ahí sin dueño válido: la
/// pelea arranca igual y su "ganador" ya no tiene hueco donde meter la carta.
/// Esa era la causa de que una pelea acabara sin premio y, antes del arreglo de
/// `run_qte`, dejara a todo el mundo colgado.
async fn clear_intents_for(state: &AppState, lobby_id: &str, player_id: &Uuid) {
    let mut intents = state.take_intents.write().await;
    if let Some(per_card) = intents.get_mut(lobby_id) {
        per_card.retain(|_, i| i.player_id != *player_id);
    }
}

/// Apunta de quién es el Elo de este jugador. Una clave mal formada se ignora:
/// se juega igual, sin Elo.
async fn remember_rating_key(state: &AppState, lobby_id: &str, player_id: Uuid, key: Option<String>) {
    let Some(key) = key.filter(|k| crate::ratings::valid_key(k)) else { return };
    let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await else { return };
    {
        // `&mut Lobby` y no la transacción: así los dos campos se toman prestados a la vez.
        let l: &mut crate::game::Lobby = &mut lobby;
        if let Some(p) = l.players.iter_mut().chain(l.spectators.iter_mut())
            .find(|p| p.id == player_id)
        {
            p.rating_key = Some(key);
        }
    }
    lobby.commit().await;
}

/// Le manda su secreto de asiento a quien se acaba de sentar a jugar. Los
/// mirones no tienen asiento y no reciben nada. Por `send_to_player`, que no
/// lo graba (ver `rec_private`).
async fn send_seat_token(state: &AppState, lobby: &crate::game::Lobby, player_id: Uuid) {
    let Some(token) = lobby.players.iter()
        .find(|p| p.id == player_id)
        .and_then(|p| p.seat_token.clone())
    else { return };
    state.send_to_player(&player_id, ServerMessage::SeatToken {
        lobby_id: lobby.id.clone(),
        token,
    }).await;
}

/// Mete al jugador en una sala recién creada y le confirma. Lo comparten
/// `CreateLobby` y `QuickMatch`, que hacen exactamente lo mismo una vez que la
/// sala existe.
async fn enter_new_lobby(
    state: &AppState,
    player_id: Uuid,
    current_lobby: &mut Option<String>,
    lobby_id: &str,
    nickname: String,
    rating_key: Option<String>,
    taunt: Option<String>,
) {
    // Sala recién creada: está vacía, no hay ningún sitio que reclamar.
    let live = std::collections::HashSet::new();
    match state.lobby_manager.join_lobby(lobby_id, player_id, nickname, &live).await {
        Ok((lobby, _)) => {
            *current_lobby = Some(lobby_id.to_string());
            remember_rating_key(state, lobby_id, player_id, rating_key).await;
            remember_taunt(state, lobby_id, player_id, taunt).await;
            state.send_to_player(&player_id, ServerMessage::LobbyCreated {
                lobby_id: lobby_id.to_string(),
                player_id: player_id.to_string(),
            }).await;
            send_seat_token(state, &lobby, player_id).await;
            send_lobby_update(state, lobby_id).await;
            send_chat_history(state, &lobby, player_id).await;
        }
        Err(e) => {
            state.send_to_player(&player_id, ServerMessage::from(e)).await;
        }
    }
}

/// Vigila la deuda de un jugador y, si se le pasa el plazo, le asigna una carta.
///
/// Se reprograma en vez de disparar a ciegas: mientras esté bloqueado por haber
/// perdido una pelea el reloj no corre, y mientras haya una pelea en marcha
/// tampoco —la carta en disputa es justo la que se está resolviendo—. Si la
/// deuda se salda antes, la tarea se va sin hacer nada.
async fn run_debt_deadline(state: AppState, lobby_id: String, player_id: Uuid) {
    let mut wait = DEBT_DEADLINE;
    // Cuántas veces se ha aplazado el plazo por un toque a tiempo. Tope por si
    // alguien lo estirara a base de intentos.
    let mut aplazos = 0;
    loop {
        sleep(wait).await;

        let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await else { return };
        if lobby.status != LobbyStatus::Playing {
            return;
        }
        // Bloqueado: el plazo se reanuda cuando pueda volver a jugar.
        if let Some(left) = lobby.stun_remaining(&player_id) {
            wait = left + DEBT_DEADLINE;
            continue;
        }
        {
            let Some(gs) = lobby.game_state.as_ref() else { return };
            // Solo se pausa el plazo de quien está peleando. Al resto no les
            // afecta la pelea, así que su cuenta atrás sigue corriendo.
            if qte_blocks(gs, player_id, None) {
                wait = Duration::from_millis(500);
                continue;
            }
            let Some(p) = gs.players.iter().find(|p| p.id == player_id) else { return };
            // Ya la tapó: nada que forzar.
            if !p.owes_card() {
                return;
            }
            // Soltó otra carta después: manda el plazo de esa deuda.
            match p.owed_since {
                Some(since) if since.elapsed() >= DEBT_DEADLINE => {}
                Some(since) => {
                    wait = DEBT_DEADLINE.saturating_sub(since.elapsed());
                    continue;
                }
                None => return,
            }
        }

        // Un toque a tiempo no puede perder contra el reloj. Coger espera
        // `CONFLICT_WINDOW` (por si otro va a por la misma carta), así que uno
        // mandado en el último instante llega al servidor DENTRO del plazo y se
        // ejecuta justo DESPUÉS: aquí se fuerzaba una carta al azar y
        // `clear_intents_for` le borraba el intento. Si hay uno vivo, se espera
        // a que se resuelva: si coge, ya no debe nada; si no, se fuerza.
        if aplazos < 3 {
            let vivo = {
                let intents = state.take_intents.read().await;
                intents.get(&lobby_id)
                    .is_some_and(|m| has_pending_take(m, &player_id, CONFLICT_WINDOW))
            };
            if vivo {
                aplazos += 1;
                wait = CONFLICT_WINDOW + Duration::from_millis(100);
                continue;
            }
        }

        let forced = {
            let Some(gs) = lobby.game_state.as_mut() else { return };
            if gs.center_cards.is_empty() {
                return;   // nada que asignar; se reintentará al soltar alguien
            }
            let pick = {
                use rand::Rng;
                let n = gs.center_cards.len();
                gs.center_cards[rand::thread_rng().gen_range(0..n)]
            };
            // Por el mismo camino que una cogida normal, para que el combo, el
            // set completado y el aviso se comporten igual.
            take_card_into_slot(gs, player_id, pick.id).map(|taken| (pick, taken))
        };
        let Some((card, (set_index, new_set, completed, gain))) = forced else { return };

        let combo_msg = {
            let Some(gs) = lobby.game_state.as_mut() else { return };
            gs.find_player_mut(&player_id).map(|p| p.owed_since = None);
            // La carta que asigna el plazo cuenta como cualquier otra: si diera
            // de más, dejar correr los 3 s sería la forma barata de subir.
            award_combo(gs, &player_id, gain, completed)
        };

        let (new_center, players_progress, mirones) = snapshot(&lobby);
        let movido = movimiento(&lobby, "forced", card.id, player_id);
        let nickname = lobby.players.iter()
            .find(|p| p.id == player_id)
            .map(|p| p.nickname.clone())
            .unwrap_or_default();
        // Los avisos salen con la sala aún cogida (ver `LobbyTxn::save`).
        lobby.save().await;
        // Ya no debe nada: cualquier intento suyo que siguiera vivo provocaría
        // una pelea que no podría ganar, porque no le queda hueco.
        clear_intents_for(&state, &lobby_id, &player_id).await;

        tracing::info!("⏱️ a {} se le acabó el plazo: carta {} asignada", nickname, card.id);
        state.send_to_player(&player_id, ServerMessage::DebtForced {
            card: CardInfo::from(card),
        }).await;
        state.send_to_player(&player_id, ServerMessage::SwapSuccess {
            set_index,
            your_new_set: Some(new_set),
            center_cards: new_center.clone(),
        }).await;
        if let Some(msg) = combo_msg {
            state.send_to_player(&player_id, msg).await;
        }
        state.broadcast_to_lobby(&lobby_id, ServerMessage::GameUpdate {
            center_cards: new_center,
            players_progress,
            spectators: mirones,
            moved: movido,
        }).await;
        return;
    }
}

/// Manda su secreto a cada persona sentada. Hace falta tras `promote_spectators`
/// (los mirones que se sientan al acabar la partida no tenían ninguno); a quien
/// ya lo tenía se le repite el mismo, que no cuesta nada.
async fn send_seat_tokens(state: &AppState, lobby_id: &str) {
    let Some(lobby) = state.lobby_manager.get_lobby(lobby_id).await else { return };
    for p in lobby.players.iter().filter(|p| !p.is_bot) {
        send_seat_token(state, &lobby, p.id).await;
    }
}

/// ¿Tiene este jugador un intento de coger vivo (dentro de la ventana de
/// conflicto)? Lo mira el plazo de la deuda antes de forzar una carta.
fn has_pending_take(intents: &HashMap<u32, TakeIntent>, player: &Uuid, within: Duration) -> bool {
    intents.values().any(|i| i.player_id == *player && i.timestamp.elapsed() < within)
}

// ─── Cuenta atrás ─────────────────────────────────────────────────────────

/// Manda la partida ya repartida (`start_game` hecho) a todos: guarda la sala,
/// abre la grabación, el `GameStart` privado de cada jugador y el arranque de
/// quien mira. Recibe la transacción abierta y la consume.
async fn launch_game(state: &AppState, lobby_id: &str, lobby: crate::game::lobby::LobbyTxn) {
    let lobby = lobby.commit_keep().await;
    // Grabar desde aquí: los GameStart de más abajo son privados y traen la
    // mano de cada uno.
    state.rec_open(lobby_id, &lobby).await;

    if let Some(game_state) = &lobby.game_state {
        // Enviar estado del juego a cada jugador (cada uno ve sus propias cartas)
        for player_state in &game_state.players {
            let your_sets: Vec<Vec<Option<CardInfo>>> = player_state.sets.iter()
                .map(set_to_info)
                .collect();

            let center_cards: Vec<CardInfo> = game_state.center_cards.iter()
                .map(|&card| CardInfo::from(card))
                .collect();

            let players: Vec<String> = game_state.players.iter()
                .map(|p| p.nickname.clone())
                .collect();

            state.send_to_player(&player_state.id, ServerMessage::GameStart {
                your_sets,
                center_cards,
                current_set: 0,
                players,
            }).await;
        }
    }
    // Quien esperaba hueco en la sala (la mesa estaba llena) ve la partida desde
    // el principio, y desde aquí el reloj de la sala le manda las manos.
    for s in &lobby.spectators {
        send_spectator_start(state, &lobby, s.id).await;
    }
    spawn_spectator_feed(state, lobby_id);
}

/// Avisa a la sala de lo que `Lobby::countdown_sync` cambió. Abrir la cuenta
/// lanza la tarea que la espera. Se puede llamar con la transacción de la sala
/// abierta: solo manda mensajes y lanza una tarea.
async fn countdown_notify(state: &AppState, lobby_id: &str, change: CountdownChange, motivo: &str) {
    match change {
        CountdownChange::None => {}
        CountdownChange::Opened(id) => {
            state.rec_line_lobby(lobby_id, "conn", serde_json::json!({
                "kind": "cuenta_atras", "fase": "inicio", "secs": COUNTDOWN.as_secs(),
            })).await;
            state.broadcast_to_lobby(lobby_id, ServerMessage::Countdown {
                seconds: COUNTDOWN.as_secs(),
            }).await;
            tokio::spawn(run_countdown(state.clone(), lobby_id.to_string(), id, COUNTDOWN));
        }
        CountdownChange::Cancelled => {
            state.rec_line_lobby(lobby_id, "conn", serde_json::json!({
                "kind": "cuenta_atras", "fase": "cancelada", "motivo": motivo,
            })).await;
            state.broadcast_to_lobby(lobby_id, ServerMessage::CountdownCancelled {
                reason: motivo.to_string(),
            }).await;
        }
    }
}

/// Para quien cambió la sala sin tener su transacción abierta (entrar, echar un
/// bot): mira si la cuenta atrás sigue valiendo y, si no, la cancela.
async fn countdown_recheck(state: &AppState, lobby_id: &str, motivo: &str) {
    let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await else { return };
    let change = lobby.countdown_sync();
    if change == CountdownChange::None {
        return;
    }
    lobby.commit().await;
    countdown_notify(state, lobby_id, change, motivo).await;
}

/// Espera la cuenta atrás `id` y, si sigue siendo la vigente y la sala sigue
/// toda lista, reparte. Una cuenta cancelada (o cancelada y reabierta) tiene
/// otro `id` y se va sin hacer nada. `dur` se inyecta para poder probarla.
async fn run_countdown(state: AppState, lobby_id: String, id: u64, dur: Duration) {
    sleep(dur).await;

    let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await else { return };
    if lobby.countdown != Some(id) || lobby.status != LobbyStatus::Ready {
        return;
    }
    lobby.countdown = None;
    if lobby.start_game().is_err() {
        // No debería pasar (Ready con menos de 2): se deja la sala en espera.
        lobby.status = LobbyStatus::Waiting;
        lobby.commit().await;
        // (a mano y no con `countdown_notify`: esa lanza esta tarea, y el ciclo
        // impide al compilador ver que la tarea es `Send`)
        state.broadcast_to_lobby(&lobby_id, ServerMessage::CountdownCancelled {
            reason: "left".to_string(),
        }).await;
        return;
    }
    launch_game(&state, &lobby_id, lobby).await;
    state.rec_line_lobby(&lobby_id, "conn", serde_json::json!({
        "kind": "cuenta_atras", "fase": "fin",
    })).await;
}

/// Corta la partida y devuelve a todos a la sala. Una caída la cancela cuando,
/// agotado el plazo de gracia, no quedan dos jugadores o ninguna persona.
async fn cancel_match(state: &AppState, lobby_id: &str, because_of: &str) {
    state.rec_line_lobby(lobby_id, "conn", serde_json::json!({
        "kind": "cancel", "por": because_of,
    })).await;
    state.rec_close(lobby_id, "cancelled").await;
    let Some(mut lobby) = state.lobby_manager.txn(lobby_id).await else { return };
    lobby.game_state = None;
    lobby.status = LobbyStatus::Waiting;
    // Por remove_player y no con retain: si la sala se queda sin nadie,
    // remove_player la fecha como vacía y así se puede reciclar.
    let caidos: Vec<Uuid> = lobby.players.iter()
        .filter(|p| p.disconnected_at.is_some())
        .map(|p| p.id)
        .collect();
    for id in &caidos {
        lobby.remove_player(id);
    }
    for p in lobby.players.iter_mut() {
        p.is_ready = false;
    }
    // La sala vuelve a estar en espera, así que los mirones se sientan; los que
    // no quepan esperan plaza en la sala.
    lobby.promote_spectators();
    let update = lobby_update_msg(state, &lobby);
    lobby.commit().await;
    state.take_intents.write().await.remove(lobby_id);

    state.broadcast_to_lobby(lobby_id, ServerMessage::GameCancelled {
        reason: format!("{because_of} se desconectó"),
        code: Some("disconnected".to_string()),
        args: Some(serde_json::json!({ "nick": because_of })),
    }).await;
    state.broadcast_to_lobby(lobby_id, update).await;
    broadcast_chat_history(state, lobby_id).await;
    send_seat_tokens(state, lobby_id).await;
    retire_orphan_bots(state, lobby_id).await;
}

/// Espera a quien se cayó y, si no vuelve, pregunta a los demás si seguir
/// esperándole (`run_vote`). Quien se fue a propósito (`voluntary`) no se
/// espera más: la partida se redimensiona sin él.
///
/// Si vuelve, `rebind_seat` le cambia el id, así que este id ya no existe en
/// el lobby y la tarea se va sin hacer nada — no hace falta cancelarla desde
/// fuera.
///
/// Es aquí, y no en el momento de la caída, donde se decide si la partida se
/// cancela: antes se cancelaba al instante cuando se caía la única persona (o
/// quedaba una sola), y quien volvía a los pocos segundos ya no tenía partida.
async fn run_grace_period(state: AppState, lobby_id: String, player_id: Uuid, voluntary: bool, gracia: Duration) {
    sleep(gracia).await;

    let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await else { return };
    // ¿Sigue esperándose a este mismo id?
    if !lobby.players.iter().any(|p| p.id == player_id && p.disconnected_at.is_some()) {
        state.rec_line_player(&player_id, "conn", serde_json::json!({
            "kind": "grace_end", "result": "volvio",
        })).await;
        return;
    }
    // La partida pudo acabar o cancelarse mientras esperábamos. Entonces no
    // hay nada que redimensionar, pero al que no volvió hay que sacarlo igual:
    // si se queda, sigue contando como jugador y, con `is_ready` en false,
    // bloquea la siguiente ronda para siempre — nadie volvería a poder empezar.
    if lobby.status != LobbyStatus::Playing || lobby.game_state.is_none() {
        // remove_player y no retain: fecha la sala como vacía si lo queda.
        lobby.remove_player(&player_id);
        let empty = lobby.players.is_empty();
        lobby.commit().await;
        if !empty {
            send_lobby_update(&state, &lobby_id).await;
        }
        retire_orphan_bots(&state, &lobby_id).await;
        return;
    }

    let nickname = lobby.players.iter()
        .find(|p| p.id == player_id)
        .map(|p| p.nickname.clone())
        .unwrap_or_default();

    // Sin dos jugadores, o sin ninguna persona, no hay partida que sostener.
    // Los bots cuentan como conectados: sin la segunda condición, 1 persona +
    // 2 bots seguían jugando entre ellos sin nadie mirando.
    let hay_persona = lobby.players.iter().any(|p| !p.is_bot && p.disconnected_at.is_none());
    if lobby.connected_count() < 2 || !hay_persona {
        // Se suelta la transacción ANTES: `cancel_match` abre la suya, y dos
        // seguidas de la misma sala se esperarían la una a la otra.
        drop(lobby);
        cancel_match(&state, &lobby_id, &nickname).await;
        return;
    }

    // Se le cayó la conexión: deciden los demás. Antes aquí se redimensionaba
    // la partida, y al principio casi ninguna prenda se puede retirar sin hacer
    // daño: sus cartas iban al centro y lo dejaban en 20 (ver `Encuesta`).
    if !voluntary {
        let Some((_, votantes)) = lobby.abrir_encuesta(player_id) else { return };
        lobby.commit().await;
        tracing::info!("🗳️ {} no volvió: encuesta en {} ({} votan)", nickname, lobby_id, votantes);
        state.rec_line_lobby(&lobby_id, "conn", serde_json::json!({
            "kind": "encuesta", "player": nickname, "votantes": votantes, "secs": VOTE_PERIOD.as_secs(),
        })).await;
        state.broadcast_to_lobby(&lobby_id, ServerMessage::WaitPoll {
            nickname,
            seconds: VOTE_PERIOD.as_secs(),
        }).await;
        tokio::spawn(run_vote(state.clone(), lobby_id, player_id));
        return;
    }

    // Retirar prendas enteras en vez de borrar sus cartas sueltas: quitar 24
    // cartas repartidas entre ~20 prendas rompe esas 20 para siempre, porque
    // cada prenda necesita sus 4 cartas exactas.
    let (retired, retired_types): (Vec<String>, Vec<u8>) = {
        let game = lobby.game_state.as_mut().expect("comprobado arriba");
        let outcome = crate::game::deck::retire_types_on_leave(game, &player_id);
        tracing::info!(
            "🧺 {} no volvió: {} prendas retiradas, {} cartas al centro, {} huecos",
            nickname, outcome.retired_types.len(),
            outcome.returned_to_center, outcome.holes_punched
        );
        (outcome.retired_types.iter().map(|t| get_clothing_name(*t).to_string()).collect(),
         outcome.retired_types.iter().copied().collect())
    };
    lobby.players.retain(|p| p.id != player_id);
    state.rec_line_lobby(&lobby_id, "conn", serde_json::json!({
        "kind": "grace_end", "result": "retirado", "player": nickname,
        "prendas": retired.len(),
    })).await;

    // El estado propio de cada uno puede haber cambiado (un hueco por una
    // prenda retirada), así que se reenvía antes del resumen común.
    let per_player: Vec<(Uuid, Vec<Vec<Option<CardInfo>>>)> = lobby.game_state.as_ref()
        .map(|g| g.players.iter()
            .map(|p| (p.id, p.sets.iter().map(|s| set_to_info(s)).collect()))
            .collect())
        .unwrap_or_default();
    let (new_center, players_progress, mirones) = snapshot(&lobby);
    lobby.commit().await;
    state.take_intents.write().await.remove(&lobby_id);

    for (pid, your_sets) in per_player {
        state.send_to_player(&pid, ServerMessage::SetsResynced {
            your_sets,
            center_cards: new_center.clone(),
        }).await;
    }
    state.broadcast_to_lobby(&lobby_id, ServerMessage::PlayerLeft {
        nickname,
        retired,
        retired_types,
    }).await;
    state.broadcast_to_lobby(&lobby_id, ServerMessage::GameUpdate {
        center_cards: new_center,
        players_progress,
        spectators: mirones,
        moved: None,
    }).await;
}

/// La encuesta por `caido` hasta que se cierra sola: volvió, todos los que
/// votan dijeron Sí, se acabó `VOTE_PERIOD` (quien no contestó cuenta como Sí)
/// o la partida terminó. Un No la cierra antes, en el manejador del voto, que
/// cancela la partida. Si se sigue esperando, vuelve a correr `GRACE_PERIOD`.
///
/// Devuelve un futuro en caja porque ella y `run_grace_period` se lanzan la
/// una a la otra: con dos `async fn` el compilador no puede cerrar el tipo.
fn run_vote(state: AppState, lobby_id: String, caido: Uuid) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(vote_until_closed(state, lobby_id, caido))
}

async fn vote_until_closed(state: AppState, lobby_id: String, caido: Uuid) {
    loop {
        sleep(Duration::from_millis(250)).await;
        let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await else { return };
        // Cerrada por un No (y la partida, cancelada).
        let Some(enc) = lobby.encuestas.get(&caido).cloned() else { return };
        let volvio = !lobby.players.iter().any(|p| p.id == caido && p.disconnected_at.is_some());
        let jugando = lobby.status == LobbyStatus::Playing && lobby.game_state.is_some();
        let resultado = if volvio {
            "volvio"
        } else if !jugando {
            "fin"
        } else if lobby.encuesta_completa(&caido) || enc.desde.elapsed() >= VOTE_PERIOD {
            "seguir"
        } else {
            continue;
        };
        lobby.encuestas.remove(&caido);
        lobby.commit().await;
        tracing::info!("🗳️ encuesta por {} en {}: {}", enc.nickname, lobby_id, resultado);
        state.rec_line_lobby(&lobby_id, "conn", serde_json::json!({
            "kind": "encuesta_fin", "player": enc.nickname, "result": resultado, "si": enc.si.len(),
        })).await;
        state.broadcast_to_lobby(&lobby_id, ServerMessage::WaitPollClosed {
            nickname: enc.nickname.clone(),
            result: resultado.to_string(),
        }).await;
        match resultado {
            "seguir" => {
                // Otra espera, como la primera: el aviso con su cuenta atrás y,
                // al acabar, otra encuesta si sigue sin volver.
                state.rec_line_lobby(&lobby_id, "conn", serde_json::json!({
                    "kind": "grace_start", "player": enc.nickname, "secs": GRACE_PERIOD.as_secs(),
                    "voluntaria": false, "otra_vez": true,
                })).await;
                state.broadcast_to_lobby(&lobby_id, ServerMessage::PlayerDisconnected {
                    nickname: enc.nickname,
                    seconds: GRACE_PERIOD.as_secs(),
                }).await;
                tokio::spawn(run_grace_period(state.clone(), lobby_id, caido, false, GRACE_PERIOD));
            }
            // La partida terminó con él fuera: `run_grace_period` lo saca de la
            // sala (si se queda, bloquea la siguiente ronda).
            "fin" => {
                tokio::spawn(run_grace_period(state.clone(), lobby_id, caido, false, GRACE_PERIOD));
            }
            _ => {}
        }
        return;
    }
}

/// El `KickPoll` de la votación abierta, con apodos. `None` si no hay ninguna.
fn kick_poll_msg(lobby: &crate::game::Lobby) -> Option<ServerMessage> {
    let k = lobby.kick.as_ref()?;
    let nick = |ids: &[Uuid]| -> Vec<String> {
        ids.iter()
            .filter_map(|id| lobby.players.iter().find(|p| p.id == *id))
            .map(|p| p.nickname.clone())
            .collect()
    };
    Some(ServerMessage::KickPoll {
        target: k.target.to_string(),
        nickname: k.target_nick.clone(),
        initiator: k.initiator_nick.clone(),
        seconds: crate::game::lobby::KICK_PERIOD.saturating_sub(k.desde.elapsed()).as_secs(),
        voters: nick(&k.voters),
        yes: nick(&k.yes),
    })
}

/// Cuenta cómo acabó una votación para echar a alguien. Con la transacción ya
/// escrita y soltada: abre las suyas.
async fn announce_kick(state: &AppState, lobby_id: &str, fin: crate::game::lobby::KickEnd) {
    tracing::info!("🗳️ votación para echar a {} en {}: {}", fin.nickname, lobby_id, fin.result);
    state.broadcast_to_lobby(lobby_id, ServerMessage::KickPollEnded {
        nickname: fin.nickname.clone(),
        result: fin.result.to_string(),
    }).await;
    if fin.result == "expulsado" {
        // Ya no está en la sala, así que la difusión de arriba no le llegó.
        state.send_to_player(&fin.target, ServerMessage::Kicked).await;
        // Su plaza es de quien esperaba hueco; luego el resto ve la sala sin él.
        seat_waiting_spectators(state, lobby_id).await;
        send_lobby_update(state, lobby_id).await;
        // Si quien queda ya estaba listo, arranca la cuenta atrás por la misma
        // ruta que `SetReady` (`countdown_sync`).
        countdown_recheck(state, lobby_id, "left").await;
    }
}

/// Vigila la votación abierta hasta que se cierra: plazo, o cambios en la sala
/// (alguien se va, empieza la partida). Los votos los cierran ellos mismos.
async fn run_kick_poll(state: AppState, lobby_id: String) {
    loop {
        sleep(Duration::from_millis(250)).await;
        let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await else { return };
        if lobby.kick.is_none() {
            return;
        }
        if let Some(fin) = lobby.kick_tick() {
            lobby.commit().await;
            announce_kick(&state, &lobby_id, fin).await;
            return;
        }
    }
}

/// Si lo echaron de esta sala hace poco, cuánto le falta para poder volver (ni
/// jugando ni mirando).
async fn expulsado_de(state: &AppState, lobby_id: &str, nickname: &str, key: Option<&str>, token: Option<&str>) -> Option<Duration> {
    state.lobby_manager.get_lobby(lobby_id).await?
        .expulsion_restante(nickname, key, token, Instant::now())
}

/// ¿Le impide jugar a este jugador la pelea que haya en curso?
///
/// Solo a quien pelea, y solo sobre la carta en disputa. Antes una pelea
/// paraba la mesa entera: los otros dos jugadores se quedaban mirando aunque no
/// tuvieran nada que ver. Una pelea dura un instante, pero pasan a menudo, y
/// entre todas se comían buena parte de la partida de los demás.
fn qte_blocks(
    game_state: &crate::game::models::GameState,
    player_id: Uuid,
    card_id: Option<u32>,
) -> bool {
    // Te frena tu propia pelea, y la carta que se esté peleando frena a todos.
    // Las peleas ajenas por otras cartas no frenan a nadie.
    game_state.qte_of_player(&player_id).is_some()
        || card_id.is_some_and(|c| game_state.qte_for_card(c).is_some())
}

/// Saca la carta del centro y la mete en el hueco que ese jugador debe.
/// `None` si la carta ya no está o el jugador no debe nada.
///
/// El tercer valor dice si esa carta **completó** el set. Es el único sitio
/// donde una carta entra en un hueco, así que es también el único momento en
/// que un set puede pasar a estar completo: detectarlo aquí evita recalcularlo
/// por todos lados.
fn take_card_into_slot(
    game_state: &mut crate::game::models::GameState,
    player_id: Uuid,
    card_id: u32,
) -> Option<(usize, Vec<Option<CardInfo>>, bool, u32)> {
    let idx = game_state.center_cards.iter().position(|c| c.id == card_id)?;
    let p = game_state.players.iter().position(|p| p.id == player_id)?;
    let (set_index, card_index) = game_state.players[p].owed_slot?;

    let was_complete = game_state.players[p].is_set_complete(set_index);
    let card = game_state.center_cards.remove(idx);

    // Cuánto vale para la racha se mide ANTES de colocarla: si no, la carta
    // recién puesta cuenta como "ya la tenía" y todo vale el doble.
    let gain = game_state.players[p].combo_gain_for_take(card.clothing_type, set_index);

    game_state.players[p].sets[set_index][card_index] = Some(card);
    game_state.players[p].owed_slot = None;
    game_state.players[p].owed_since = None;
    game_state.players[p].note_take(card.clothing_type, set_index);
    let completed = !was_complete && game_state.players[p].is_set_complete(set_index);
    Some((set_index, set_to_info(&game_state.players[p].sets[set_index]), completed, gain))
}

/// Suma eslabones a la racha y devuelve el aviso para ese jugador.
///
/// `base_gain` es lo que vale la jugada en sí, en centésimas de multiplicador.
/// Cerrar un set suma aparte, porque puede pasar a la vez.
fn award_combo(
    game_state: &mut crate::game::models::GameState,
    player_id: &Uuid,
    base_gain_x100: u32,
    completed_a_set: bool,
) -> Option<ServerMessage> {
    let p = game_state.find_player_mut(player_id)?;
    let gain = base_gain_x100 + if completed_a_set { COMBO_GAIN_SET_DONE_X100 } else { 0 };
    let points = p.add_combo(gain);
    Some(combo_update_for(p, points))
}

/// El aviso de racha tal y como lo ve su dueño.
fn combo_update_for(p: &crate::game::models::PlayerState, points: u32) -> ServerMessage {
    ServerMessage::ComboUpdate {
        combo: p.combo,
        multiplier_x100: p.combo_multiplier_x100(),
        window_ms: COMBO_WINDOW.as_millis() as u64,
        points,
        frenzy_ready: p.frenzy_ready,
        // Lo que costará el siguiente. Sube medio punto cada vez, y el jugador
        // tiene que poder verlo: si no, la barra parece que se atasca antes de
        // llenarse y no se entiende por qué.
        frenzy_cost_x100: p.frenzy_cost_x100(),
    }
}

/// Corta la racha (perder una pelea) y devuelve el aviso, si había algo que
/// cortar. Perder se castiga por regla y no esperando a que venza la ventana:
/// la ventana (4 s) dura más que el bloqueo (3 s), así que si no se cortara
/// aquí la racha sobreviviría a la derrota.
fn break_combo(
    game_state: &mut crate::game::models::GameState,
    player_id: &Uuid,
) -> Option<ServerMessage> {
    let p = game_state.find_player_mut(player_id)?;
    if p.combo == 0 {
        return None;
    }
    p.reset_combo();
    Some(ServerMessage::ComboUpdate {
        combo: 0,
        multiplier_x100: COMBO_BASE_X100,
        window_ms: 0,
        points: 0,
        // Un frenesí ya ganado no se pierde por perder una pelea.
        frenzy_ready: p.frenzy_ready,
        frenzy_cost_x100: p.frenzy_cost_x100(),
    })
}


/// Quién gana una pelea. Devuelve `(gana el primero, el perdedor había cedido)`.
///
/// Aparte para poder probarlo: el resto de la resolución vive dentro de una
/// función async con sockets de por medio, y estas tres reglas —ceder pierde,
/// los clicks deciden el resto, el empate es `Tie` (muerte súbita, ver `needs_tiebreak`)— son justo las que
/// no pueden salir mal en silencio.
fn decide_fight(
    qte: &crate::game::QteState,
    a: Uuid,
    b: Uuid,
) -> FightOutcome {
    // Ceder pierde, se hubiera pulsado lo que se hubiera pulsado.
    if qte.conceded_by == Some(a) {
        return FightOutcome::Conceded(false);
    }
    if qte.conceded_by == Some(b) {
        return FightOutcome::Conceded(true);
    }
    let clicks_a = *qte.clicks.get(&a).unwrap_or(&0);
    let clicks_b = *qte.clicks.get(&b).unwrap_or(&0);
    match clicks_a.cmp(&clicks_b) {
        std::cmp::Ordering::Greater => FightOutcome::Won(true),
        std::cmp::Ordering::Less => FightOutcome::Won(false),
        std::cmp::Ordering::Equal => FightOutcome::Tie,
    }
}

/// Resultado de mirar una pelea cuando se acaba el tiempo. El `bool` es
/// "gana `a`" (el primero de los dos).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum FightOutcome {
    Won(bool),
    /// Perdió quien cedió; el `bool` sigue siendo "gana `a`".
    Conceded(bool),
    /// Mismos clicks (incluido 0-0) y nadie cedió.
    Tie,
}

/// ¿Toca otra ronda de muerte súbita? Solo con empate y por debajo del tope.
fn needs_tiebreak(outcome: FightOutcome, rounds_done: u32) -> bool {
    outcome == FightOutcome::Tie && rounds_done < MAX_TIEBREAKS
}

/// Manda el marcador `n` veces, una cada `tick_ms`, y para antes si alguien cede.
async fn qte_ticks(state: &AppState, lobby_id: &str, card_id: u32, n: u64, tick_ms: u64) {
    for _ in 0..n {
        sleep(Duration::from_millis(tick_ms)).await;
        let mut cedida = false;
        if let Some(lobby) = state.lobby_manager.get_lobby(lobby_id).await {
            if let Some(gs) = &lobby.game_state {
                if let Some(qte) = gs.qte_for_card(card_id) {
                    cedida = qte.conceded_by.is_some();
                    let clicks: std::collections::HashMap<String, u32> = qte.participants.iter()
                        .map(|(id, name)| (name.clone(), *qte.clicks.get(id).unwrap_or(&0)))
                        .collect();
                    state.broadcast_to_lobby(lobby_id, ServerMessage::QteUpdate { card_id, clicks }).await;
                }
            }
        }
        if cedida {
            break;
        }
    }
}

/// Ejecuta el QTE: envía updates cada 500ms y resuelve al finalizar
async fn run_qte(
    state: AppState,
    lobby_id: String,
    card_id: u32,
    p_a: QtePlayerData,
    p_b: QtePlayerData,
) {
    // Marcador cada tick hasta agotar la pelea, o menos si alguien cede (solo
    // la pelea de ESTA carta: si no, dos peleas a la vez se pisaban).
    qte_ticks(&state, &lobby_id, card_id, QTE_MS / QTE_TICK_MS, QTE_TICK_MS).await;

    // Empate (incluido 0-0) sin cesión: rondas extra de muerte súbita con los
    // contadores a cero, hasta romperlo o llegar al tope (entonces, al azar).
    // `mutate` y no `txn`: solo reinicia los clicks y no hay nada que anidar.
    let mut tiebreaks: u32 = 0;
    loop {
        let (a, b) = (p_a.player_id, p_b.player_id);
        let hay_ronda = state.lobby_manager.mutate(&lobby_id, |lobby| {
            let qte = lobby.game_state.as_mut()?.active_qtes.iter_mut()
                .find(|q| q.card_id == card_id)?;
            if !needs_tiebreak(decide_fight(qte, a, b), tiebreaks) {
                return None;
            }
            qte.clicks.clear();
            Some(())
        }).await.flatten().is_some();
        if !hay_ronda {
            break;
        }
        tiebreaks += 1;
        state.broadcast_to_lobby(&lobby_id, ServerMessage::QteTiebreak {
            card_id, round: tiebreaks, duration: SUDDEN_MS,
        }).await;
        qte_ticks(&state, &lobby_id, card_id, SUDDEN_MS / SUDDEN_TICK_MS, SUDDEN_TICK_MS).await;
    }

    // Resolver QTE: determinar ganador
    if let Some(mut lobby) = state.lobby_manager.txn(&lobby_id).await {
        let outcome = {
            let game_state = match lobby.game_state.as_mut() {
                Some(gs) => gs,
                None => return,
            };
            // La pelea de ESTA carta. Coger "la pelea activa" resolvía la de
            // otra pareja con los participantes de ésta: el resultado salía 0-0
            // y ganaba quien estuviera primero en la lista.
            let qte = match game_state.take_qte_for_card(card_id) {
                Some(q) => q,
                None => return,
            };

            let (gana_a, cedio_el_perdedor, al_azar) =
                match decide_fight(&qte, p_a.player_id, p_b.player_id) {
                    FightOutcome::Won(a) => (a, false, false),
                    FightOutcome::Conceded(a) => (a, true, false),
                    // Tras el tope de rondas extra: moneda al aire.
                    FightOutcome::Tie => (rand::random::<bool>(), false, true),
                };
            let final_clicks: std::collections::HashMap<String, u32> = qte.participants.iter()
                .map(|(id, name)| (name.clone(), *qte.clicks.get(id).unwrap_or(&0)))
                .collect();
            let (winner, loser) = if gana_a {
                (p_a.clone(), p_b.clone())
            } else {
                (p_b.clone(), p_a.clone())
            };

            // El ganador se lleva la carta a su hueco.
            //
            // Puede fallar: si su deuda se saldó por otro camino mientras duraba
            // la pelea, ya no tiene hueco donde meterla. Antes aquí había un
            // `return` a secas y eso se saltaba el QteResolved de más abajo —
            // con lo que TODOS los clientes de esa pelea se quedaban con el
            // overlay abierto y sin poder jugar, para siempre. Una partida
            // medida así movió 92 cartas en dos minutos y luego nada en seis.
            // La pelea tiene que resolverse siempre, aunque no haya premio.
            // Se acabó la pelea: el reloj de la racha vuelve a correr donde se
            // quedó. Al perdedor se le corta igualmente más abajo, pero eso es
            // una regla del juego y no el reloj comiéndosela mientras peleaba.
            for (id, _) in &qte.participants {
                if let Some(p) = game_state.find_player_mut(id) { p.thaw_combo(); }
            }

            let awarded = take_card_into_slot(game_state, winner.player_id, card_id);

            // Ganar una pelea es la jugada que más queremos que se busque, así
            // que paga más eslabones que coger una carta sin disputa. Perder
            // corta la racha: la ventana dura más que el bloqueo, así que si no
            // se cortara aquí, perder no costaría la racha.
            //
            // Sin premio no hay ni racha ni castigo: una pelea que no reparte
            // carta no puede además bloquear al que la perdió.
            //
            // Ceder es otra cosa que perder: pierdes la carta, pero ni te corta
            // la racha ni te bloquea. Lo que compras rindiéndote son los
            // segundos que ibas a pasar machacando; si encima costara lo mismo
            // que perder, no habría ningún motivo para tocar la bandera.
            let (winner_combo, loser_combo) = match &awarded {
                Some((_, _, completed, _)) => (
                    award_combo(game_state, &winner.player_id, COMBO_GAIN_FIGHT_WON_X100, *completed),
                    if cedio_el_perdedor { None } else { break_combo(game_state, &loser.player_id) },
                ),
                None => (None, None),
            };

            let new_center: Vec<CardInfo> = game_state.center_cards.iter()
                .map(|&c| CardInfo::from(c)).collect();
            let players_progress: Vec<PlayerProgress> = game_state.players.iter()
                .map(|p| PlayerProgress {
                    nickname: p.nickname.clone(),
                    completed_sets: p.count_completed_sets(),
                    finished: p.finished_position.is_some(),
                    on_fire: p.is_on_fire(),
                }).collect();
            (winner, loser, awarded, new_center, players_progress,
             winner_combo, loser_combo, cedio_el_perdedor, final_clicks, al_azar)
        };

        let (winner, loser, awarded, new_center, players_progress,
             winner_combo, loser_combo, cedio_el_perdedor, final_clicks, al_azar) = outcome;
        if awarded.is_some() && !cedio_el_perdedor {
            // Perder cuesta unos segundos sin poder intercambiar. No hay ningún
            // mensaje de "has perdido": el tablero apagándose es el aviso.
            // Ceder no: el sentido de rendirse es volver a jugar YA.
            lobby.stun_player(&loser.player_id);
        } else if awarded.is_none() {
            tracing::warn!(
                "pelea por la carta {} sin premio: {} ya no tenía hueco; se resuelve sin carta ni bloqueo",
                card_id, winner.nickname
            );
        }
        let mirones = lobby.spectators.len();
        if awarded.is_some() { note_take(&state, &lobby, &lobby_id, card_id, winner.player_id, true); }
        let movido = if awarded.is_some() { movimiento(&lobby, "fight", card_id, winner.player_id) } else { None };
        // Los avisos salen con la sala aún cogida (ver `LobbyTxn::save`).
        lobby.save().await;

        // Broadcast: esta pelea se acabó. Va con la carta porque puede haber
        // otra en marcha, y quien esté en ésa no debe cerrar la suya.
        state.broadcast_to_lobby(&lobby_id, ServerMessage::QteResolved {
            card_id,
            winner: winner.nickname.clone(),
            clicks: Some(final_clicks),
            tiebreaks: (tiebreaks > 0).then_some(tiebreaks),
            random: al_azar.then_some(true),
        }).await;

        // El reparto solo va si hubo premio. El QteResolved de arriba ya salió
        // pase lo que pase, que es lo que impide que nadie se quede colgado.
        if let Some((winner_set, winner_new_set, _, _)) = awarded {
            state.send_to_player(&winner.player_id, ServerMessage::SwapSuccess {
                set_index: winner_set,
                your_new_set: Some(winner_new_set),
                center_cards: new_center.clone(),
            }).await;
            if let Some(msg) = winner_combo {
                state.send_to_player(&winner.player_id, msg).await;
            }

            // Perdedor: swap_failed (el cliente no lo muestra) + el bloqueo.
            // Quien cedió se queda sin la carta pero sin bloqueo: vuelve a
            // jugar en el momento, que es justo lo que ha comprado.
            state.send_to_player(&loser.player_id,
                ServerMessage::swap_failed("lost_card", "Perdiste la carta", "gone")).await;
            if !cedio_el_perdedor {
                state.send_to_player(&loser.player_id, ServerMessage::Stunned {
                    ms: STUN_DURATION.as_millis() as u64,
                }).await;
            }
            if let Some(msg) = loser_combo {
                state.send_to_player(&loser.player_id, msg).await;
            }
        }

        // Todos: actualización del centro
        state.broadcast_to_lobby(&lobby_id, ServerMessage::GameUpdate {
            center_cards: new_center,
            players_progress,
            spectators: mirones,
            moved: movido,
        }).await;
    }
}

fn calculate_points(position: u8) -> u32 {
    match position {
        1 => 100,
        2 => 75,
        3 => 50,
        _ => 25,
    }
}

/// Helper: Envía actualización del lobby a todos los jugadores
async fn send_lobby_update(state: &AppState, lobby_id: &str) {
    if let Some(lobby) = state.lobby_manager.get_lobby(lobby_id).await {
        state.broadcast_to_lobby(lobby_id, lobby_update_msg(state, &lobby)).await;
    }
}

/// El `LobbyUpdate` de una sala, con el Elo de cada uno en la clasificación que
/// tocaría jugar ahora (`Lobby::pool`). Es el único sitio que lo construye:
/// había cuatro a mano y cualquier campo nuevo se habría olvidado en alguno.
///
/// Los bots llevan el Elo fijo de su dificultad (el que cuenta en el cálculo);
/// las personas, el suyo en esa clasificación, o `START` si aún no han jugado.
/// Una persona sin clave de Elo (pestaña antigua) va sin Elo: sin chip.
fn lobby_update_msg(state: &AppState, lobby: &crate::game::Lobby) -> ServerMessage {
    let pool = lobby.pool();
    let claves: Vec<Option<String>> = lobby.players.iter()
        .map(|p| if p.is_bot { None } else { p.rating_key.clone() })
        .collect();
    let vista = state.ratings.lobby_view(&claves, pool);
    let players = lobby.players.iter().zip(vista).map(|(p, v)| {
        let (elo, top3) = if p.is_bot {
            (p.bot_level.map(crate::elo::bot_rating), false)
        } else {
            match v { Some((r, t)) => (Some(r), t), None => (None, false) }
        };
        PlayerInfo {
            id: p.id.to_string(),
            nickname: p.nickname.clone(),
            is_ready: p.is_ready,
            is_bot: p.is_bot,
            elo,
            top3,
        }
    }).collect();
    ServerMessage::LobbyUpdate {
        players,
        ready_count: lobby.ready_count(),
        max_players: lobby.max_players,
        spectators: lobby.spectators.len(),
        pool,
        status: lobby.status_name().to_string(),
        queue: lobby.spectators.iter().filter(|s| s.want_seat).map(|s| s.id.to_string()).collect(),
        oldest: lobby.oldest_human().map(|id| id.to_string()),
    }
}

/// La lista pública de salas, tal como se manda al conectar y al pedirla.
async fn lobby_list_msg(state: &AppState) -> ServerMessage {
    ServerMessage::LobbyList {
        lobbies: state.lobby_manager.list_available_lobbies().await
            .into_iter()
            .map(|l| LobbyInfo {
                status: l.status_name().to_string(),
                spectators: l.spectators.len(),
                id: l.id,
                player_count: l.players.len(),
                max_players: l.max_players,
            })
            .collect(),
    }
}

/// Al volver todos a la sala (fin de partida o partida cancelada) se les manda
/// el chat de nuevo: quien recargó durante la partida no lo recibió (en partida
/// no se manda) y volvería a una sala con el historial vacío.
async fn broadcast_chat_history(state: &AppState, lobby_id: &str) {
    let Some(lobby) = state.lobby_manager.get_lobby(lobby_id).await else { return };
    state.broadcast_to_lobby(lobby_id, ServerMessage::ChatHistory {
        messages: lobby.chat.iter().cloned().collect(),
    }).await;
}

/// Le manda a quien entra o vuelve el chat de la sala. No en partida: el chat
/// es de la sala de espera, y lo que se manda en partida acabaría en una
/// grabación pública (`rec_private` también lo salta, por si acaso).
async fn send_chat_history(state: &AppState, lobby: &crate::game::Lobby, player_id: Uuid) {
    if lobby.status == LobbyStatus::Playing {
        return;
    }
    state.send_to_player(&player_id, ServerMessage::ChatHistory {
        messages: lobby.chat.iter().cloned().collect(),
    }).await;
    // Y, con una votación para echar a alguien abierta, la votación tal como
    // está (segundos que quedan y votos): quien recarga o llega tarde no se
    // queda sin ella. Cada camino de entrada pasa por aquí.
    if let Some(poll) = kick_poll_msg(lobby) {
        state.send_to_player(&player_id, poll).await;
    }
}

#[cfg(test)]
mod qte_scope_tests {
    use super::*;
    use crate::game::models::{Card, GameState, PlayerState, QteState};

    fn state_with_fight(fighters: [Uuid; 2], card_id: u32) -> GameState {
        let sets = [[Card::new(0, 1); 4]; 6];
        let players = fighters.iter()
            .map(|id| PlayerState::new(*id, "x".to_string(), sets))
            .collect();
        let mut gs = GameState::new(players, vec![Card::new(card_id, 3)]);
        gs.active_qtes.push(QteState {
            participants: fighters.iter().map(|id| (*id, "x".to_string())).collect(),
            card_id,
            clicks: std::collections::HashMap::new(),
            conceded_by: None,
        });
        gs
    }

    #[test]
    fn a_fight_stops_only_the_two_fighting() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let mirando = Uuid::new_v4();
        let gs = state_with_fight([a, b], 7);

        assert!(qte_blocks(&gs, a, None), "el que pelea no juega a la vez");
        assert!(qte_blocks(&gs, b, None));
        // Lo que rompía la partida a los demás: la mesa entera parada.
        assert!(!qte_blocks(&gs, mirando, None), "no tiene nada que ver con esa pelea");
    }

    #[test]
    fn the_contested_card_is_off_limits_to_everyone() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let mirando = Uuid::new_v4();
        let gs = state_with_fight([a, b], 7);

        assert!(qte_blocks(&gs, mirando, Some(7)), "se la llevaría en mitad de la pelea");
        assert!(!qte_blocks(&gs, mirando, Some(8)), "esa no la pelea nadie");
    }

    // ── Ceder la carta ──

    #[test]
    fn conceding_loses_the_card_however_hard_you_clicked() {
        // El caso que importa: te rindes DESPUÉS de haber pulsado más que el
        // otro. Si mandaran los clicks, ceder no serviría de nada.
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let mut gs = state_with_fight([a, b], 7);
        let qte = &mut gs.active_qtes[0];
        qte.clicks.insert(a, 30);
        qte.clicks.insert(b, 2);
        qte.conceded_by = Some(a);

        assert_eq!(decide_fight(&gs.active_qtes[0], a, b), FightOutcome::Conceded(false),
            "quien cede pierde aunque llevara 30 a 2, y consta que fue por rendirse");
    }

    #[test]
    fn without_a_concession_the_clicks_decide() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let mut gs = state_with_fight([a, b], 7);
        gs.active_qtes[0].clicks.insert(a, 4);
        gs.active_qtes[0].clicks.insert(b, 9);

        assert_eq!(decide_fight(&gs.active_qtes[0], a, b), FightOutcome::Won(false),
            "gana quien más pulsó; nadie cedió: el perdedor sí se lleva bloqueo y corte de racha");
        gs.active_qtes[0].clicks.insert(a, 10);
        assert_eq!(decide_fight(&gs.active_qtes[0], a, b), FightOutcome::Won(true));
    }

    #[test]
    fn a_tie_is_a_tie_not_a_win_for_the_last_to_click() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let mut gs = state_with_fight([a, b], 7);
        assert_eq!(decide_fight(&gs.active_qtes[0], a, b), FightOutcome::Tie, "0-0");
        gs.active_qtes[0].clicks.insert(a, 5);
        gs.active_qtes[0].clicks.insert(b, 5);
        assert_eq!(decide_fight(&gs.active_qtes[0], a, b), FightOutcome::Tie, "5-5");
    }

    #[test]
    fn conceding_beats_a_tie() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let mut gs = state_with_fight([a, b], 7);
        gs.active_qtes[0].clicks.insert(a, 5);
        gs.active_qtes[0].clicks.insert(b, 5);
        gs.active_qtes[0].conceded_by = Some(b);
        assert_eq!(decide_fight(&gs.active_qtes[0], a, b), FightOutcome::Conceded(true));
        assert!(!needs_tiebreak(FightOutcome::Conceded(true), 0), "ceder en empate no abre ronda");
    }

    #[test]
    fn tiebreak_rounds_run_until_broken_then_fall_to_chance() {
        // Simula el bucle de run_qte: empate, empate, gana alguien = 2 rondas extra.
        let mut rondas = 0;
        for r in [FightOutcome::Tie, FightOutcome::Tie, FightOutcome::Won(true)] {
            if needs_tiebreak(r, rondas) { rondas += 1; } else { break; }
        }
        assert_eq!(rondas, 2);
        // Siempre empatados: tras MAX_TIEBREAKS no hay más y decide el azar.
        let mut rondas = 0;
        while needs_tiebreak(FightOutcome::Tie, rondas) { rondas += 1; }
        assert_eq!(rondas, MAX_TIEBREAKS);
        assert!(!needs_tiebreak(FightOutcome::Won(false), 0));
    }

    #[test]
    fn without_a_fight_nothing_is_blocked() {
        let a = Uuid::new_v4();
        let sets = [[Card::new(0, 1); 4]; 6];
        let gs = GameState::new(
            vec![PlayerState::new(a, "x".to_string(), sets)],
            vec![Card::new(7, 3)],
        );
        assert!(!qte_blocks(&gs, a, Some(7)));
    }
}

#[cfg(test)]
mod pending_take_tests {
    use super::*;

    fn intent(player: Uuid, hace: Duration) -> TakeIntent {
        TakeIntent {
            player_id: player,
            nickname: "x".into(),
            timestamp: Instant::now().checked_sub(hace).unwrap(),
        }
    }

    // El plazo de 3 s se comía un toque mandado en el último instante: coger
    // espera 300 ms y el reloj vencía dentro de esa espera.
    #[test]
    fn a_take_still_inside_its_window_holds_the_deadline() {
        let (yo, otro) = (Uuid::new_v4(), Uuid::new_v4());
        let mut m = HashMap::new();
        m.insert(7, intent(yo, Duration::from_millis(50)));
        assert!(has_pending_take(&m, &yo, CONFLICT_WINDOW));
        assert!(!has_pending_take(&m, &otro, CONFLICT_WINDOW), "el intento de otro no cuenta");
    }

    #[test]
    fn an_old_intent_does_not() {
        let yo = Uuid::new_v4();
        let mut m = HashMap::new();
        m.insert(7, intent(yo, Duration::from_millis(900)));
        assert!(!has_pending_take(&m, &yo, CONFLICT_WINDOW));
        assert!(!has_pending_take(&HashMap::new(), &yo, CONFLICT_WINDOW));
    }

    // «Ya la tenía»: si la carta se fue antes de que pudieras verlo, es pelea.
    #[test]
    fn no_pudo_verlo_si_aun_la_tocaba_libre() {
        let ms = Duration::from_millis;
        // Una persona que la toca es que la veía libre: pelea, sea cual sea su ping.
        assert!(no_pudo_verlo(false, ms(100)));
        assert!(no_pudo_verlo(false, ms(1500)), "la veía libre: pelea, no robo");
        // Pasado el seguro del cliente (2,5 s) la petición es vieja.
        assert!(!no_pudo_verlo(false, ms(3100)));
        // Un bot solo en lo que tarda su jugada.
        assert!(no_pudo_verlo(true, ms(50)));
        assert!(!no_pudo_verlo(true, ms(90)));
    }
}

#[cfg(test)]
mod spectator_tests {
    use super::*;
    use crate::game::models::{Card, GameState, PlayerState};

    /// Dos jugadores con 24 cartas cada una (ids 0..23 y 24..47) y 4 en el centro.
    fn partida() -> (GameState, Uuid, Uuid) {
        let mano = |desde: u32| {
            let mut sets = [[Card::new(0, 0); 4]; 6];
            for (s, set) in sets.iter_mut().enumerate() {
                for (i, c) in set.iter_mut().enumerate() {
                    *c = Card::new(desde + (s * 4 + i) as u32, s as u8);
                }
            }
            sets
        };
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let centro = (100..104).map(|id| Card::new(id, 9)).collect();
        let gs = GameState::new(vec![
            PlayerState::new(a, "Ana".into(), mano(0)),
            PlayerState::new(b, "Beto".into(), mano(24)),
        ], centro);
        (gs, a, b)
    }

    // El fotograma de las grabaciones y la foto de quien mira salen de la misma
    // función. Esto fija la forma del fotograma, que el visor de grabaciones y
    // `tools/` leen: sacar `player_snapshot` no puede cambiarla.
    #[test]
    fn the_recording_keyframe_keeps_its_shape() {
        let (mut gs, _, _) = partida();
        gs.players[0].flipped_sets[2] = true;
        let linea = keyframe_json(&gs, 1234, serde_json::Map::new());
        let j: serde_json::Value = serde_json::from_str(linea.trim()).unwrap();
        assert_eq!(j["t"], "key");
        assert_eq!(j["ms"], 1234);
        assert_eq!(j["center"], serde_json::json!([100, 101, 102, 103]));
        assert_eq!(j["qtes"], serde_json::json!([]));

        let ana = j["players"]["Ana"].as_object().unwrap();
        let mut claves: Vec<&str> = ana.keys().map(|k| k.as_str()).collect();
        claves.sort();
        assert_eq!(claves, ["cur", "fin", "flip", "frenzy", "mult", "owed", "pts", "sets", "verif"]);
        assert_eq!(ana["sets"][0], serde_json::json!([0, 1, 2, 3]));
        assert_eq!(ana["sets"][5], serde_json::json!([20, 21, 22, 23]));
        assert_eq!(ana["cur"], 0);
        assert_eq!(ana["flip"], serde_json::json!([false, false, true, false, false, false]));
        assert!(ana["owed"].is_null() && ana["fin"].is_null());
        assert_eq!(ana["verif"], false);
        assert_eq!(j["players"]["Beto"]["sets"][0], serde_json::json!([24, 25, 26, 27]));
    }

    #[test]
    fn a_spectator_sees_every_hand_with_its_debt_and_its_revealed_sets() {
        let (mut gs, a, _) = partida();
        // Ana suelta la carta 6 (set 1, posición 2): deja un hueco y lo debe.
        gs.players.iter_mut().find(|p| p.id == a).unwrap().sets[1][2] = None;
        gs.players.iter_mut().find(|p| p.id == a).unwrap().owed_slot = Some((1, 2));
        gs.players[1].flipped_sets[4] = true;
        gs.center_cards.push(Card::new(6, 1));

        let ServerMessage::SpectatorState { players, center, qtes } = spectator_state_msg(&gs)
            else { panic!("no es la foto") };
        assert_eq!(players.keys().map(String::as_str).collect::<Vec<_>>(), ["Ana", "Beto"], "las manos de TODOS");
        assert_eq!(players["Ana"].sets[1], vec![Some(4), Some(5), None, Some(7)], "el hueco viaja como null");
        assert_eq!(players["Ana"].owed, Some((1, 2)));
        assert_eq!(players["Beto"].sets[3], vec![Some(36), Some(37), Some(38), Some(39)]);
        assert!(players["Beto"].flip[4], "lo que ha enseñado");
        assert_eq!(center, vec![100, 101, 102, 103, 6]);
        assert!(qtes.is_empty());
    }

    // El reloj de la sala compara la foto serializada con la anterior para no
    // mandar lo que no cambió: tiene que salir idéntica si el estado es el mismo.
    #[test]
    fn the_same_state_gives_the_same_fingerprint_and_a_change_gives_another() {
        let (mut gs, _, _) = partida();
        let huella = |gs: &GameState| serde_json::to_string(&spectator_state_msg(gs)).unwrap();
        assert_eq!(huella(&gs), huella(&gs));
        let antes = huella(&gs);
        gs.players[0].current_set_index = 3;
        assert_ne!(huella(&gs), antes, "cambiar de set se nota");
    }

    #[test]
    fn the_card_table_has_the_center_and_every_hand() {
        let (gs, _, _) = partida();
        let ServerMessage::SpectatorCards { cards } = spectator_cards_msg(&gs) else { panic!() };
        assert_eq!(cards.len(), 24 * 2 + 4, "las dos manos y el centro");
        assert_eq!(cards[&30].c, 1, "la prenda de la carta 30 (set 1 de Beto)");
        assert!(!cards[&100].n.is_empty(), "con su nombre");
        let j = serde_json::to_value(spectator_cards_msg(&gs)).unwrap();
        assert_eq!(j["type"], "spectator_cards");
        assert_eq!(j["cards"]["30"]["c"], 1, "misma forma que `cards` de la cabecera de una grabación");
    }
}
#[cfg(test)]
mod cuenta_atras_tests {
    use super::*;

    /// Una sala con dos jugadores sin listo y un `AppState` que graba en un
    /// directorio temporal (no en `recordings/` del repo).
    async fn sala() -> (AppState, String, Uuid, Uuid) {
        let mut state = AppState::new();
        let dir = std::env::temp_dir().join(format!("piles-test-{}", Uuid::new_v4()));
        state.rec = Arc::new(crate::record::Recorder::new(dir));
        let id = state.lobby_manager.create_lobby(4, true).await;
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        state.lobby_manager.mutate(&id, |l| {
            l.add_player(a, "Ana".into()).unwrap();
            l.add_player(b, "Beto".into()).unwrap();
        }).await;
        (state, id, a, b)
    }

    /// Marca y abre/cancela la cuenta como hace el handler de `SetReady`.
    async fn listo(state: &AppState, id: &str, who: Uuid, ready: bool) -> CountdownChange {
        let mut l = state.lobby_manager.txn(id).await.unwrap();
        l.set_player_ready(&who, ready).unwrap();
        let c = l.countdown_sync();
        l.commit().await;
        c
    }

    async fn status(state: &AppState, id: &str) -> LobbyStatus {
        state.lobby_manager.get_lobby(id).await.unwrap().status
    }

    /// Quien ya ganó su puesto (o está verificando) no puede seguir moviendo cartas:
    /// se llevaría las que otros necesitan. Los demás juegan igual.
    #[tokio::test]
    async fn who_finished_or_is_verifying_cannot_play_on() {
        let (state, id, a, b) = sala().await;
        listo(&state, &id, a, true).await;
        let CountdownChange::Opened(n) = listo(&state, &id, b, true).await else { panic!("no se abrió") };
        run_countdown(state.clone(), id.clone(), n, Duration::from_millis(1)).await;
        state.lobby_manager.mutate(&id, |l| {
            let gs = l.game_state.as_mut().unwrap();
            gs.find_player_mut(&a).unwrap().finished_position = Some(1);
        }).await;
        let debe = |who: Uuid| { let state = state.clone(); let id = id.clone(); async move {
            state.lobby_manager.get_lobby(&id).await.unwrap().game_state.unwrap()
                .players.iter().find(|p| p.id == who).unwrap().owed_slot
        }};
        for who in [a, b] {
            let mut sala = Some(id.clone());
            handle_client_message(ClientMessage::DropCard { my_card_index: 0 }, who, &mut sala, &state).await;
        }
        assert_eq!(debe(a).await, None, "Ana ya terminó: no suelta");
        assert!(debe(b).await.is_some(), "Beto sigue jugando: suelta");

        // Verificando, tampoco. Antes se le salda la deuda: debiendo, voltear ya se ignora.
        let volteado = |verificando: bool| { let state = state.clone(); let id = id.clone(); async move {
            state.lobby_manager.mutate(&id, |l| {
                let p = l.game_state.as_mut().unwrap().find_player_mut(&b).unwrap();
                if let Some((s, c)) = p.owed_slot.take() { p.sets[s][c] = Some(crate::game::models::Card::new(999, 0)); }
                p.owed_since = None;
                p.is_verifying = verificando;
                p.flipped_sets = [false; 6];
            }).await;
            let mut sala = Some(id.clone());
            handle_client_message(ClientMessage::FlipSet { set_index: 2 }, b, &mut sala, &state).await;
            state.lobby_manager.get_lobby(&id).await.unwrap().game_state.unwrap()
                .players.iter().find(|p| p.id == b).unwrap().flipped_sets[2]
        }};
        assert!(!volteado(true).await, "verificando: no voltea");
        assert!(volteado(false).await, "sin verificar: voltea (la prueba de arriba no es por otra causa)");
    }

    /// Los bots entran por handle_client_message con «🤖 Bot n»: la limpieza de apodos
    /// (solo para lo que llega por el socket) no puede quitarles el 🤖, o el segundo
    /// bot choca con el primero («Bot 1» ya existe) y no entra.
    #[tokio::test]
    async fn bots_keep_their_robot_name() {
        let (state, id, _, _) = sala().await;
        for n in [1, 2] {
            let mut actual = None;
            handle_client_message(ClientMessage::JoinLobby {
                lobby_id: id.clone(), nickname: format!("🤖 Bot {n}"), rating_key: None,
                taunt: None, seat_token: None, spectate: false,
            }, Uuid::new_v4(), &mut actual, &state).await;
        }
        let l = state.lobby_manager.get_lobby(&id).await.unwrap();
        let nombres: Vec<&str> = l.players.iter().map(|p| p.nickname.as_str()).collect();
        assert_eq!(nombres, ["Ana", "Beto", "🤖 Bot 1", "🤖 Bot 2"]);
    }

    #[tokio::test]
    async fn starts_only_after_the_countdown() {
        let (state, id, a, b) = sala().await;
        assert_eq!(listo(&state, &id, a, true).await, CountdownChange::None);
        let CountdownChange::Opened(n) = listo(&state, &id, b, true).await else { panic!("no se abrió") };
        assert_eq!(status(&state, &id).await, LobbyStatus::Ready, "aún no reparte");
        tokio::spawn(run_countdown(state.clone(), id.clone(), n, Duration::from_millis(80)));
        sleep(Duration::from_millis(30)).await;
        assert_eq!(status(&state, &id).await, LobbyStatus::Ready);
        sleep(Duration::from_millis(150)).await;
        let l = state.lobby_manager.get_lobby(&id).await.unwrap();
        assert_eq!(l.status, LobbyStatus::Playing);
        assert!(l.game_state.is_some());
        assert!(l.countdown.is_none());
    }

    #[tokio::test]
    async fn unready_cancels_and_the_old_task_does_nothing() {
        let (state, id, a, b) = sala().await;
        listo(&state, &id, a, true).await;
        let CountdownChange::Opened(n) = listo(&state, &id, b, true).await else { panic!() };
        tokio::spawn(run_countdown(state.clone(), id.clone(), n, Duration::from_millis(60)));
        assert_eq!(listo(&state, &id, b, false).await, CountdownChange::Cancelled);
        sleep(Duration::from_millis(150)).await;
        assert_eq!(status(&state, &id).await, LobbyStatus::Waiting);
    }

    #[tokio::test]
    async fn cancel_then_reopen_starts_once_with_the_last_countdown() {
        let (state, id, a, b) = sala().await;
        listo(&state, &id, a, true).await;
        let CountdownChange::Opened(n1) = listo(&state, &id, b, true).await else { panic!() };
        tokio::spawn(run_countdown(state.clone(), id.clone(), n1, Duration::from_millis(60)));
        assert_eq!(listo(&state, &id, b, false).await, CountdownChange::Cancelled);
        let CountdownChange::Opened(n2) = listo(&state, &id, b, true).await else { panic!() };
        assert_ne!(n1, n2);
        tokio::spawn(run_countdown(state.clone(), id.clone(), n2, Duration::from_millis(200)));
        sleep(Duration::from_millis(120)).await;
        assert_eq!(status(&state, &id).await, LobbyStatus::Ready, "la vieja no arranca a su hora");
        sleep(Duration::from_millis(250)).await;
        assert_eq!(status(&state, &id).await, LobbyStatus::Playing);
    }

    #[tokio::test]
    async fn leaving_or_a_newcomer_cancels() {
        let (state, id, a, b) = sala().await;
        listo(&state, &id, a, true).await;
        listo(&state, &id, b, true).await;
        let mut l = state.lobby_manager.txn(&id).await.unwrap();
        l.add_player(Uuid::new_v4(), "Caro".into()).unwrap();
        assert_eq!(l.countdown_sync(), CountdownChange::Cancelled, "entra uno sin listo");
        l.commit().await;

        let (state, id, a, b) = sala().await;
        listo(&state, &id, a, true).await;
        listo(&state, &id, b, true).await;
        let mut l = state.lobby_manager.txn(&id).await.unwrap();
        l.remove_player(&b);
        assert_eq!(l.countdown_sync(), CountdownChange::Cancelled, "sale uno");
        l.commit().await;
    }
}
