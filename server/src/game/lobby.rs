use super::models::{PlayerState, GameState};
use super::messages::Fail;
use super::deck::{generate_deck, distribute_cards};
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, RwLock};
use uuid::Uuid;
use std::time::{Duration, Instant};

/// Cuánto sobrevive un lobby vacío antes de reciclarse.
const EMPTY_LOBBY_TTL: Duration = Duration::from_secs(30 * 60);

/// Cuánto se le espera a quien se le cae la conexión en plena partida.
///
/// Durante este rato su sitio y sus cartas siguen en la mesa y los demás
/// juegan igual. Al agotarse, la partida se redimensiona a un jugador menos
/// retirando prendas enteras (`deck::retire_types_on_leave`) en vez de borrar
/// sus cartas sueltas, que era lo que dejaba la partida sin solución.
pub const GRACE_PERIOD: Duration = Duration::from_secs(30);

/// Lo que se espera a la única persona de una sala con bots si se le cae la
/// conexión. En el móvil basta con cambiar de app: el navegador suspende la
/// pestaña y el socket muere. Nadie más está esperando, así que se le da más
/// tiempo; mientras, los bots no juegan (`hay_persona_conectada`).
pub const GRACE_SOLO: Duration = Duration::from_secs(120);

/// Cuánto dura la encuesta "¿seguimos esperando a X?" que se abre cuando a
/// quien se le cayó la conexión se le acaba `GRACE_PERIOD`. Quien no contesta
/// cuenta como Sí.
pub const VOTE_PERIOD: Duration = Duration::from_secs(15);

/// La encuesta por alguien que se cayó y no volvió a tiempo.
///
/// Antes, al agotarse la espera, la partida se redimensionaba sin él y sus
/// cartas no retiradas iban al centro: al principio de la partida casi ninguna
/// prenda se puede retirar sin hacer daño, y el centro pasaba de 4 a 20 cartas
/// (2026-10-06, sala CUX5KZ). Ahora deciden los demás: votan las personas
/// conectadas (los bots no); basta un No para cancelar la partida, y si todos
/// dicen Sí —o no contestan— se le espera otro `GRACE_PERIOD`.
#[derive(Debug, Clone)]
pub struct Encuesta {
    pub nickname: String,
    pub votantes: Vec<Uuid>,
    pub si: Vec<Uuid>,
    pub desde: Instant,
}

/// Cuánto dura la votación para echar a alguien de la sala de espera.
pub const KICK_PERIOD: Duration = Duration::from_secs(15);

/// Tras una votación que no echó a nadie, quien la abrió no puede repetirla
/// contra la misma persona durante este rato (para que no sirva de acoso).
pub const KICK_COOLDOWN: Duration = Duration::from_secs(30);

/// Cuánto no puede volver a esa sala quien fue echado (como jugador ni mirando).
pub const KICK_BAN: Duration = Duration::from_secs(5 * 60);

/// La votación para echar a `target` de la sala de espera. Votan todas las
/// personas sentadas salvo él; quien la abrió cuenta como Sí. Se echa si **todos**
/// dicen Sí; un solo No o agotar `KICK_PERIOD` la tumba.
#[derive(Debug, Clone)]
pub struct KickPoll {
    pub target: Uuid,
    pub target_nick: String,
    pub initiator: Uuid,
    pub initiator_nick: String,
    pub voters: Vec<Uuid>,
    pub yes: Vec<Uuid>,
    /// Apodo de cada votante al abrirla: en la sala de espera quien recarga la
    /// página deja su asiento y vuelve con otro id, y así recupera su voto.
    pub voter_nicks: Vec<(Uuid, String)>,
    pub desde: Instant,
}

/// Cómo acabó una votación (`result`: ver `ServerMessage::KickPollEnded`).
#[derive(Debug, Clone, PartialEq)]
pub struct KickEnd {
    pub result: &'static str,
    pub target: Uuid,
    pub nickname: String,
}

/// Quien fue echado, con todo lo que lo identifica al volver (el id cambia en
/// cada conexión; el apodo, la clave de Elo y el secreto del asiento no).
#[derive(Debug, Clone)]
pub struct Expulsado {
    pub nickname: String,
    pub rating_key: Option<String>,
    pub seat_token: Option<String>,
    /// Cuándo lo echaron: el castigo dura `KICK_BAN` desde aquí.
    pub desde: Instant,
}

/// Lo que hace un voto.
#[derive(Debug, Clone, PartialEq)]
pub enum Voto {
    /// Contó como Sí; la encuesta sigue abierta.
    Si,
    /// Fue un No: la encuesta se cierra y la partida se cancela.
    Cancelar,
}

/// Estado de un lobby
#[derive(Debug, Clone, PartialEq)]
pub enum LobbyStatus {
    Waiting,   // Esperando jugadores
    Ready,     // Todos listos, próximo a iniciar
    Playing,   // Juego en progreso
}

/// Información de un jugador en el lobby
#[derive(Debug, Clone)]
pub struct LobbyPlayer {
    pub id: Uuid,
    pub nickname: String,
    pub is_ready: bool,
    /// Hasta cuándo este jugador no puede intercambiar por haber perdido una
    /// pelea de cartas. Es el castigo por perder — y el aviso: no hay ningún
    /// texto que diga "has perdido", se nota porque el tablero se apaga.
    /// Se comprueba en el servidor, así que no basta con tocar el cliente.
    pub stunned_until: Option<Instant>,
    /// Desde cuándo se le cayó la conexión en plena partida. Mientras esté
    /// puesto, su sitio y sus cartas siguen ahí: los demás pueden seguir
    /// jugando y él tiene `GRACE_PERIOD` para volver.
    pub disconnected_at: Option<Instant>,
    /// Es un bot. Para el resto del servidor da igual —juega por el mismo
    /// camino que una persona—, pero hace falta para poder echarlo, para
    /// enseñarlo marcado y para no tratarlo como alguien a quien esperar si se
    /// le "cae" la conexión.
    pub is_bot: bool,
    /// Con qué dificultad juega, si es un bot: su Elo fijo sale de aquí.
    pub bot_level: Option<crate::bot::Difficulty>,
    /// De quién es su Elo (`anon:…` / `sm:…`). No se reenvía a nadie.
    pub rating_key: Option<String>,
    /// Id de su burla (validado contra 	aunts::IDS). Los bots no tienen.
    pub taunt: Option<String>,
    /// Secreto del asiento: lo que demuestra que quien vuelve es quien se
    /// sentó. Lo recibe solo el dueño (y no se graba), y con él recupera el
    /// asiento al instante aunque la conexión vieja siga pareciendo viva.
    ///
    /// Antes el asiento se reclamaba por apodo y solo si el servidor ya había
    /// notado la caída — hasta ~100 s después en un socket muerto, y todos los
    /// reintentos chocaban con "Ya hay alguien llamado…". `None` en los
    /// mirones, que no tienen asiento que recuperar.
    pub seat_token: Option<String>,
    /// Solo mirones: se sentará solo en cuanto haya hueco. `true` en quien llegó
    /// con la sala llena o la partida en marcha (esperan plaza); `false` en quien
    /// miró por gusto o se pasó a espectador desde la mesa: ese no se sienta
    /// hasta que lo pida (`Lobby::set_spectator`).
    pub want_seat: bool,
}

/// 128 bits aleatorios en hexadecimal.
pub fn new_seat_token() -> String {
    use rand::Rng;
    let bytes: [u8; 16] = rand::thread_rng().gen();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Cuánto dura el bloqueo tras perder una pelea.
///
/// 3 s en una partida donde un set se completa en segundos es un castigo de
/// verdad. Ceder la carta (`GiveUpCard`) **no** pasa por aquí: quien cede
/// pierde la carta pero no se bloquea ni pierde la racha. Lo que se gana
/// rindiéndose son los segundos que ibas a pasar machacando una pelea perdida;
/// si además costara el bloqueo no lo usaría nadie. Ver `run_qte`.
///
/// Es más corto que `COMBO_WINDOW` (4 s) a propósito: el bloqueo no debe
/// comerse la racha por sí solo, así que perder la corta por regla explícita
/// (ver `break_combo` en websocket.rs).
pub const STUN_DURATION: Duration = Duration::from_secs(3);

/// Cuánto puedes tener una carta soltada sin coger otra.
///
/// Al agotarse, el servidor te asigna una del centro al azar. Existe porque el
/// hueco no cuesta nada mientras no lo tapes: con varios jugadores —y sobre
/// todo con bots— soltando y sin prisa, el centro se quedaba fijo en 7 u 8
/// cartas y dejaba de poder leerse. Además empuja al ritmo que queremos:
/// sueltas y coges, no sueltas y piensas.
///
/// La cuenta se pausa mientras estás bloqueado por perder una pelea: perder ya
/// cuesta la carta y tres segundos parado, y encima una carta al azar sería un
/// tercer castigo por el mismo error.
pub const DEBT_DEADLINE: Duration = Duration::from_secs(3);

/// Cuánto se espera, con todos listos, antes de repartir. Hay tiempo de
/// desmarcarse (o de que entre alguien) antes de que arranque.
///
/// 5 s: el cliente lo llena hacia atrás desde el final — los últimos 3 son el
/// 3, 2, 1 y lo que sobra, la pelea por la carta que alguien gana y alza
/// (menú de la mesa). Va en el mensaje `countdown`, así que el cliente no
/// necesita saberlo de antemano.
pub const COUNTDOWN: Duration = Duration::from_secs(5);

/// Qué cambió en la cuenta atrás de una sala (ver `Lobby::countdown_sync`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountdownChange {
    None,
    /// Se abrió; lleva su número de generación.
    Opened(u64),
    Cancelled,
}

/// Representa un lobby de juego
#[derive(Debug, Clone)]
pub struct Lobby {
    pub id: String,
    pub players: Vec<LobbyPlayer>,
    pub max_players: u8,
    pub status: LobbyStatus,
    /// Si sale en la lista de salas abiertas. Las salas son públicas por
    /// defecto; quien hospeda puede marcarla privada y entonces solo se entra
    /// con el código o el QR.
    ///
    /// Hace falta de verdad: `list_available_lobbies` devolvía **todas** las
    /// salas en espera, así que en cuanto el cliente empezara a enseñar la
    /// lista, una sala compartida por QR entre amigos quedaría abierta a
    /// cualquiera sin que nadie lo hubiera pedido.
    pub is_public: bool,
    pub game_state: Option<GameState>,
    /// Quien llegó con la partida ya empezada. Mira, no juega.
    ///
    /// Lista aparte y **no** dentro de `players` a propósito: `players` manda
    /// en el tamaño del mazo, en `is_full`, en el recuento de "listos", en los
    /// rankings y en el umbral que cancela la partida. Meter aquí a un mirón
    /// rompería las cinco cosas a la vez.
    pub spectators: Vec<LobbyPlayer>,
    /// Desde cuándo el lobby está vacío. Se mantiene reutilizable un rato
    /// para que quien se desconecta pueda volver a su misma sala; pasado
    /// `EMPTY_LOBBY_TTL` se recicla.
    pub empty_since: Option<Instant>,
    /// Quién jugaba al empezar la partida, para el Elo. Hace falta aparte de
    /// `players` porque quien se va a mitad desaparece de ahí, y tiene que
    /// contar igual (último).
    pub seats: Vec<crate::elo::Seat>,
    /// El chat de la sala de espera: dura lo que dure la sala (los reinicios
    /// del servidor la borran, igual que a ella). Con tope, ver `push_chat`.
    pub chat: std::collections::VecDeque<super::messages::ChatLine>,
    /// Encuestas abiertas, por el id de quien se cayó (ver `Encuesta`).
    pub encuestas: HashMap<Uuid, Encuesta>,
    /// Generación de la cuenta atrás abierta (`None` si no hay ninguna). La
    /// tarea que la espera solo arranca la partida si sigue siendo la suya.
    pub countdown: Option<u64>,
    /// Contador de generaciones: cada cuenta atrás nueva toma el siguiente.
    pub countdown_seq: u64,
    /// La votación para echar a alguien, si hay una (solo una por sala).
    pub kick: Option<KickPoll>,
    /// A quién se echó de esta sala: no vuelve a entrar (ni a mirar).
    pub expulsados: Vec<Expulsado>,
    /// (quien votó, a quién, hasta cuándo): el enfriamiento de `KICK_COOLDOWN`.
    pub kick_enfriamiento: Vec<(String, String, Instant)>,
}

impl Lobby {
    /// Pone la cuenta atrás al día con el estado de la sala: se abre si la sala
    /// está `Ready` y no había ninguna, se cancela si ya no lo está. Quien
    /// llama avisa a la sala según lo devuelto. No recalcula `status`.
    pub fn countdown_sync(&mut self) -> CountdownChange {
        match (self.status == LobbyStatus::Ready, self.countdown) {
            (true, None) => {
                self.countdown_seq += 1;
                self.countdown = Some(self.countdown_seq);
                CountdownChange::Opened(self.countdown_seq)
            }
            (false, Some(_)) => {
                self.countdown = None;
                CountdownChange::Cancelled
            }
            _ => CountdownChange::None,
        }
    }

    /// Crea un nuevo lobby. Público por defecto; `set_public` lo cambia.
    pub fn new(lobby_id: String, max_players: u8) -> Self {
        Self {
            id: lobby_id,
            players: Vec::new(),
            max_players: max_players.clamp(2, 8),
            status: LobbyStatus::Waiting,
            is_public: true,
            game_state: None,
            spectators: Vec::new(),
            empty_since: None,
            seats: Vec::new(),
            chat: std::collections::VecDeque::new(),
            encuestas: HashMap::new(),
            countdown: None,
            countdown_seq: 0,
            kick: None,
            expulsados: Vec::new(),
            kick_enfriamiento: Vec::new(),
        }
    }

    // ── Votación para echar a alguien de la sala de espera ──

    /// Quién puede abrir la votación: la persona sentada que lleva más tiempo.
    /// `players` conserva el orden en que cada uno se sentó (un mirón que se
    /// sienta va al final; `rebind_seat` no mueve a nadie), así que no hace
    /// falta ningún campo de antigüedad.
    pub fn oldest_human(&self) -> Option<Uuid> {
        self.players.iter()
            .find(|p| !p.is_bot && p.disconnected_at.is_none())
            .map(|p| p.id)
    }

    /// Abre la votación de `initiator` contra `target`. Si ya la decide el
    /// propio iniciador (no hay nadie más que vote) devuelve cómo acabó.
    pub fn start_kick(&mut self, initiator: Uuid, target: Uuid) -> Result<Option<KickEnd>, Fail> {
        if self.status != LobbyStatus::Waiting {
            return Err(Fail::new("kick_only_waiting", "Solo se puede votar en la sala de espera"));
        }
        if self.kick.is_some() {
            return Err(Fail::new("kick_busy", "Ya hay una votación en marcha"));
        }
        if self.oldest_human() != Some(initiator) {
            return Err(Fail::new("kick_only_oldest", "Solo quien lleva más tiempo sentado puede abrir la votación"));
        }
        let Some(t) = self.players.iter().find(|p| p.id == target && !p.is_bot && p.id != initiator) else {
            return Err(Fail::new("kick_bad_target", "Solo se puede votar para echar a otra persona sentada"));
        };
        let (target_nick, initiator_nick) = (
            t.nickname.clone(),
            self.players.iter().find(|p| p.id == initiator).map(|p| p.nickname.clone()).unwrap_or_default(),
        );
        let ahora = Instant::now();
        self.kick_enfriamiento.retain(|(_, _, hasta)| *hasta > ahora);
        if let Some((_, _, hasta)) = self.kick_enfriamiento.iter()
            .find(|(i, t, _)| *i == initiator_nick && *t == target_nick)
        {
            let secs = (*hasta - ahora).as_secs() + 1;
            return Err(Fail::new("kick_cooldown", format!("Espera {secs} s para volver a votar a {target_nick}"))
                .with(serde_json::json!({ "secs": secs, "nick": target_nick })));
        }
        let voters: Vec<Uuid> = self.players.iter()
            .filter(|p| !p.is_bot && p.disconnected_at.is_none() && p.id != target)
            .map(|p| p.id)
            .collect();
        let voter_nicks = self.players.iter()
            .filter(|p| voters.contains(&p.id)).map(|p| (p.id, p.nickname.clone())).collect();
        self.kick = Some(KickPoll {
            target, target_nick, initiator, initiator_nick, voters, yes: vec![initiator], voter_nicks, desde: ahora,
        });
        Ok(self.kick_tick())
    }

    /// El voto de `voter`. `None` si no hay votación o a él no le toca votar;
    /// si no, `Some(Some(fin))` cuando el voto la cierra y `Some(None)` si sigue.
    pub fn kick_vote(&mut self, voter: &Uuid, yes: bool) -> Option<Option<KickEnd>> {
        let k = self.kick.as_mut()?;
        if !k.voters.contains(voter) {
            return None;
        }
        if !yes {
            let k = self.kick.take()?;
            return Some(Some(self.kick_close(k, "rechazado")));
        }
        if !k.yes.contains(voter) {
            k.yes.push(*voter);
        }
        Some(self.kick_tick())
    }

    /// Revisa la votación contra el estado de la sala y la cierra si toca: ya
    /// dijeron Sí todos los votantes que siguen aquí (se fue alguien: se
    /// recalcula con los que quedan), se acabó el plazo, se fue el votado o quien
    /// la abrió, o empezó la partida. La llama la tarea de la votación cada 250 ms
    /// y también cada voto.
    pub fn kick_tick(&mut self) -> Option<KickEnd> {
        let k = self.kick.clone()?;
        let aqui = |id: &Uuid| self.players.iter().any(|p| p.id == *id && p.disconnected_at.is_none());
        let result = if self.status != LobbyStatus::Waiting || !aqui(&k.initiator) {
            "cancelada"
        } else if !self.players.iter().any(|p| p.id == k.target) {
            "salio"
        } else if k.voters.iter().filter(|v| aqui(v)).all(|v| k.yes.contains(v)) {
            "expulsado"
        } else if k.desde.elapsed() >= KICK_PERIOD {
            "tiempo"
        } else {
            return None;
        };
        self.kick = None;
        Some(self.kick_close(k, result))
    }

    /// Aplica el final: si se echa, fuera de la sala y apuntado para que no
    /// vuelva; si no, enfriamiento para el mismo par (salvo que el votado se
    /// fuera solo).
    fn kick_close(&mut self, k: KickPoll, result: &'static str) -> KickEnd {
        self.kick = None;
        if result == "expulsado" {
            if let Some(p) = self.players.iter().find(|p| p.id == k.target) {
                self.expulsados.push(Expulsado {
                    nickname: p.nickname.clone(),
                    rating_key: p.rating_key.clone(),
                    seat_token: p.seat_token.clone(),
                    desde: Instant::now(),
                });
            }
            self.remove_player(&k.target);
        } else if result != "salio" {
            self.kick_enfriamiento.push((k.initiator_nick, k.target_nick.clone(), Instant::now() + KICK_COOLDOWN));
        }
        KickEnd { result, target: k.target, nickname: k.target_nick }
    }

    /// Si lo echaron de esta sala hace menos de `KICK_BAN`, cuánto le falta.
    /// Se le reconoce por apodo, por clave de Elo (el mismo navegador con otro
    /// apodo) o por el secreto de su asiento. `ahora` se pasa para poder probarlo.
    pub fn expulsion_restante(&self, nickname: &str, rating_key: Option<&str>, seat_token: Option<&str>, ahora: Instant) -> Option<Duration> {
        self.expulsados.iter()
            .filter(|e| e.nickname == nickname
                || (rating_key.is_some() && e.rating_key.as_deref() == rating_key)
                || (seat_token.is_some() && e.seat_token.as_deref() == seat_token))
            .filter_map(|e| KICK_BAN.checked_sub(ahora.saturating_duration_since(e.desde)).filter(|d| !d.is_zero()))
            .max()
    }

    /// Abre la encuesta por `caido`: votan las personas conectadas que no son
    /// él. Devuelve su nickname y cuántos votan.
    pub fn abrir_encuesta(&mut self, caido: Uuid) -> Option<(String, usize)> {
        let nickname = self.players.iter().find(|p| p.id == caido)?.nickname.clone();
        let votantes: Vec<Uuid> = self.players.iter()
            .filter(|p| !p.is_bot && p.disconnected_at.is_none() && p.id != caido)
            .map(|p| p.id)
            .collect();
        let n = votantes.len();
        self.encuestas.insert(caido, Encuesta { nickname: nickname.clone(), votantes, si: Vec::new(), desde: Instant::now() });
        Some((nickname, n))
    }

    /// El voto de `votante` en la encuesta por `nickname`. `None` si no hay
    /// encuesta por esa persona o a él no le toca votar.
    pub fn votar(&mut self, votante: &Uuid, nickname: &str, seguir: bool) -> Option<Voto> {
        let caido = *self.encuestas.iter().find(|(_, e)| e.nickname == nickname)?.0;
        let enc = self.encuestas.get_mut(&caido)?;
        if !enc.votantes.contains(votante) {
            return None;
        }
        if !seguir {
            self.encuestas.remove(&caido);
            return Some(Voto::Cancelar);
        }
        if !enc.si.contains(votante) {
            enc.si.push(*votante);
        }
        Some(Voto::Si)
    }

    /// Ya dijo Sí cada votante que sigue conectado: no hace falta esperar al
    /// final del plazo.
    pub fn encuesta_completa(&self, caido: &Uuid) -> bool {
        let Some(e) = self.encuestas.get(caido) else { return false };
        e.votantes.iter()
            .filter(|v| self.players.iter().any(|p| p.id == **v && p.disconnected_at.is_none()))
            .all(|v| e.si.contains(v))
    }

    /// Añade una línea al chat y tira las más viejas si pasa de `chat::KEEP`.
    pub fn push_chat(&mut self, line: super::messages::ChatLine) {
        self.chat.push_back(line);
        while self.chat.len() > crate::chat::KEEP {
            self.chat.pop_front();
        }
    }

    /// De qué clasificación sería la partida de esta sala tal como está: con
    /// algún bot, `fun` (aunque jueguen varias personas); solo personas,
    /// `glory`. Es la regla de `elo::pool`, aplicada antes de empezar.
    pub fn pool(&self) -> crate::elo::Pool {
        if self.players.iter().any(|p| p.is_bot) {
            crate::elo::Pool::Fun
        } else {
            crate::elo::Pool::Glory
        }
    }

    /// Agrega un jugador al lobby. `true` si entró **mirando**.
    ///
    /// Llegar con la partida empezada ya no es un error: antes devolvía "El
    /// juego ya ha comenzado" y te quedabas fuera mirando una pantalla de
    /// error. Ahora entras igual, sin jugar. Que un espectador le sople cartas
    /// a alguien es un riesgo asumido: esto es para jugar entre amigos.
    #[cfg(test)]
    pub fn add_player(&mut self, player_id: Uuid, nickname: String) -> Result<bool, Fail> {
        self.add_player_as(player_id, nickname, false)
    }

    /// Como `add_player`, pudiendo pedir entrar **mirando** (`spectate`). Con la
    /// partida en marcha, o con la mesa llena, se entra mirando igual y esperando
    /// plaza (`want_seat`); mirar por gusto no cancela una cuenta atrás.
    pub fn add_player_as(&mut self, player_id: Uuid, nickname: String, spectate: bool) -> Result<bool, Fail> {
        if self.players.iter().chain(&self.spectators).any(|p| p.nickname == nickname) {
            return Err(Fail::new("name_taken", format!("Ya hay alguien llamado «{nickname}» en esta sala. Cambia tu nombre en el inicio y vuelve a intentarlo."))
                .with(serde_json::json!({ "nick": nickname })));
        }

        let nuevo = LobbyPlayer {
            id: player_id,
            nickname,
            is_ready: false,
            stunned_until: None,
            disconnected_at: None,
            is_bot: false,
            bot_level: None,
            rating_key: None,
            taunt: None,
            seat_token: None,
            want_seat: false,
        };

        // Con partida en curso —o sin sitio en la mesa— se entra a mirar, y se
        // espera plaza; si se pidió mirar, se mira por gusto.
        let en_partida = self.status == LobbyStatus::Playing;
        let llena = self.players.len() >= self.max_players as usize;
        if en_partida || llena || spectate {
            let mut nuevo = nuevo;
            nuevo.want_seat = en_partida || !spectate;
            self.spectators.push(nuevo);
            self.empty_since = None;
            return Ok(true);
        }

        let mut nuevo = nuevo;
        nuevo.seat_token = Some(new_seat_token());
        // Con una votación abierta, quien vuelve con el apodo de un votante que
        // se fue (una recarga) recupera su sitio en ella y su voto.
        if let Some(k) = self.kick.as_mut() {
            let (players, nuevo_id) = (&self.players, nuevo.id);
            if let Some((viejo, _)) = k.voter_nicks.iter_mut()
                .find(|(v, n)| *n == nuevo.nickname && !players.iter().any(|p| p.id == *v))
            {
                let old = std::mem::replace(viejo, nuevo_id);
                for v in k.voters.iter_mut().chain(k.yes.iter_mut()) {
                    if *v == old { *v = nuevo_id; }
                }
            }
        }
        self.players.push(nuevo);
        self.empty_since = None;
        // Ya no están todos listos: si había cuenta atrás, se corta.
        if self.status == LobbyStatus::Ready {
            self.status = LobbyStatus::Waiting;
        }
        Ok(false)
    }

    /// ¿Está mirando en vez de jugando?
    pub fn is_spectator(&self, player_id: &Uuid) -> bool {
        self.spectators.iter().any(|s| s.id == *player_id)
    }

    /// Los espectadores pasan a jugadores cuando la sala vuelve a estar en
    /// espera. Devuelve los que se han sentado.
    ///
    /// **Los que no caben se quedan en `spectators`**, esperando hueco, en vez
    /// de salir de la sala: la mesa llena sigue mandando (no se echa a nadie
    /// para hacerles sitio), pero quien miraba la partida se queda en la sala de
    /// espera para la siguiente y se sienta en cuanto haya un hueco. Si la
    /// siguiente partida arranca antes, la miran. Se llama otra vez cada vez que
    /// se libera una plaza (`seat_waiting_spectators`).
    ///
    /// Sin esto se quedarían mirando para siempre una sala que ya no juega.
    pub fn promote_spectators(&mut self) -> Vec<Uuid> {
        let mut sentados = Vec::new();
        let mut siguen = Vec::new();
        for mut s in std::mem::take(&mut self.spectators) {
            if s.want_seat && self.players.len() < self.max_players as usize {
                // Ahora tiene asiento, y con él su secreto. Quien llama se lo
                // manda (`send_seat_tokens`): el mirón no tenía ninguno.
                s.seat_token = Some(new_seat_token());
                sentados.push(s.id);
                self.players.push(s);
            } else {
                siguen.push(s);
            }
        }
        self.spectators = siguen;
        if !sentados.is_empty() && self.status == LobbyStatus::Ready {
            self.status = LobbyStatus::Waiting;
        }
        if !self.players.is_empty() {
            self.empty_since = None;
        }
        sentados
    }

    /// `"playing"` con la partida en marcha, `"starting"` con la cuenta atrás
    /// abierta (todos listos) y `"waiting"` en cualquier otro caso. Es lo que
    /// viaja en `LobbyInfo` y en `LobbyUpdate`.
    pub fn status_name(&self) -> &'static str {
        match self.status {
            LobbyStatus::Playing => "playing",
            LobbyStatus::Ready => "starting",
            LobbyStatus::Waiting => "waiting",
        }
    }

    /// Cambia de rol a `player_id`: `spectate = true` lo pasa a espectador
    /// voluntario (fuera de partida; no se sienta solo), `false` lo sienta ya si
    /// hay hueco o lo deja esperando plaza. Devuelve si algo cambió (pedir lo que
    /// ya eres no hace nada). Quien llama, tras soltar la transacción, manda
    /// `send_seat_tokens`, `countdown_sync` y `lobby_update`.
    ///
    /// Un jugador que se va a mirar libera su asiento: si hay quien espera plaza,
    /// se sienta (`promote_spectators`). No reabre una cuenta atrás cancelada.
    pub fn set_spectator(&mut self, player_id: &Uuid, spectate: bool) -> Result<bool, Fail> {
        if let Some(pos) = self.spectators.iter().position(|s| s.id == *player_id) {
            if spectate {
                // Salir de la cola: se queda mirando por gusto.
                let s = &mut self.spectators[pos];
                return Ok(std::mem::replace(&mut s.want_seat, false));
            }
            if self.status != LobbyStatus::Playing && self.players.len() < self.max_players as usize {
                let mut s = self.spectators.remove(pos);
                s.seat_token = Some(new_seat_token());
                s.is_ready = false;
                s.want_seat = false;
                self.players.push(s);
                self.empty_since = None;
                // Entra uno sin listo: la cuenta atrás, si había, se corta.
                if self.status == LobbyStatus::Ready {
                    self.status = LobbyStatus::Waiting;
                }
                return Ok(true);
            }
            let s = &mut self.spectators[pos];
            return Ok(!std::mem::replace(&mut s.want_seat, true));
        }

        let pos = self.players.iter().position(|p| p.id == *player_id)
            .ok_or_else(|| Fail::new("player_not_found", "Jugador no encontrado"))?;
        if !spectate {
            return Ok(false);
        }
        if self.status == LobbyStatus::Playing {
            return Err(Fail::new("no_spectate_in_game", "No puedes pasarte a espectador con la partida en marcha"));
        }
        let mut p = self.players.remove(pos);
        p.is_ready = false;
        p.seat_token = None;
        p.want_seat = false;
        self.spectators.push(p);
        if self.status == LobbyStatus::Ready {
            self.status = LobbyStatus::Waiting;
        }
        // Su asiento es para quien esperaba plaza.
        self.promote_spectators();
        Ok(true)
    }

    /// Marca un jugador como listo
    pub fn set_player_ready(&mut self, player_id: &Uuid, ready: bool) -> Result<(), Fail> {
        // Con la partida en marcha no hay "listo" que marcar. Sin este corte,
        // un SetReady tardío (el bot, o una pestaña vieja) recalculaba el
        // estado de abajo y devolvía la sala a Waiting en plena partida.
        if self.status == LobbyStatus::Playing {
            return Err(Fail::new("game_started", "La partida ya empezó"));
        }
        let player = self.players.iter_mut()
            .find(|p| p.id == *player_id)
            .ok_or_else(|| Fail::new("player_not_found", "Jugador no encontrado"))?;

        player.is_ready = ready;

        // Verificar si todos están listos y hay al menos 2 jugadores
        if self.players.len() >= 2 && self.players.iter().all(|p| p.is_ready) {
            self.status = LobbyStatus::Ready;
        } else {
            self.status = LobbyStatus::Waiting;
        }

        Ok(())
    }

    /// Elimina un jugador del lobby (por desconexión o salida)
    /// Devuelve el nickname del jugador eliminado, si existía
    pub fn remove_player(&mut self, player_id: &Uuid) -> Option<String> {
        // Un espectador sale sin más: no tiene cartas, no cuenta para nada y
        // nadie le está esperando.
        if let Some(pos) = self.spectators.iter().position(|s| s.id == *player_id) {
            let nickname = self.spectators.remove(pos).nickname;
            // Una sala que solo tenía a quien miraba por gusto queda vacía.
            if self.players.is_empty() && self.spectators.is_empty() {
                self.empty_since = Some(Instant::now());
            }
            return Some(nickname);
        }

        let pos = self.players.iter().position(|p| p.id == *player_id)?;
        let nickname = self.players.remove(pos).nickname;

        // Eliminar del game_state si había partida en curso
        if let Some(game) = &mut self.game_state {
            game.players.retain(|p| p.id != *player_id);
        }

        // Un lobby vacío NO se da por terminado: quien se desconecta (o
        // cierra la pestaña sin querer) tiene que poder volver a su misma
        // sala, y los demás tienen que poder seguir entrando con el mismo
        // código. Marcarlo como terminado lo mataba para siempre.
        if self.players.is_empty() {
            self.status = LobbyStatus::Waiting;
            self.game_state = None;
            // Con alguien mirando por gusto dentro, la sala no está vacía.
            if self.spectators.is_empty() {
                self.empty_since = Some(Instant::now());
            }
        } else if self.status == LobbyStatus::Ready {
            // Revalidar: si alguien se fue con la cuenta atrás abierta, se
            // cancela (y no se reabre hasta que alguien se marque de nuevo).
            self.status = LobbyStatus::Waiting;
        } else if self.status == LobbyStatus::Waiting
            && self.players.len() >= 2 && self.players.iter().all(|p| p.is_ready)
        {
            // Se fue (o lo echaron) el único que no estaba listo: ya lo está
            // todo. Quien llama abre la cuenta atrás (`countdown_sync`), como
            // cuando el último pulsa «Listo».
            self.status = LobbyStatus::Ready;
        }

        Some(nickname)
    }

    /// Inicia el juego y genera el estado inicial
    pub fn start_game(&mut self) -> Result<(), String> {
        if self.status != LobbyStatus::Ready {
            return Err("No todos los jugadores están listos".to_string());
        }

        if self.players.len() < 2 {
            return Err("Se necesitan al menos 2 jugadores".to_string());
        }

        // Generar el mazo
        let num_players = self.players.len() as u8;
        let deck = generate_deck(num_players);
        let (player_sets, center_cards) = distribute_cards(deck, num_players);

        // Crear PlayerState para cada jugador
        let player_states: Vec<PlayerState> = self.players.iter()
            .enumerate()
            .map(|(idx, lobby_player)| {
                PlayerState::new(
                    lobby_player.id,
                    lobby_player.nickname.clone(),
                    player_sets[idx]
                )
            })
            .collect();

        // Crear el estado del juego
        self.game_state = Some(GameState::new(player_states, center_cards.to_vec()));

        // Quién se sienta, para el Elo. Por apodo: al reconectar cambia el id,
        // el apodo no.
        self.seats = self.players.iter().map(|p| crate::elo::Seat {
            nickname: p.nickname.clone(),
            key: p.rating_key.clone(),
            bot: p.bot_level,
            finish: crate::elo::Finish::Left,
        }).collect();

        self.status = LobbyStatus::Playing;
        self.countdown = None;

        // Resetear is_ready para que la siguiente ronda no arranque prematuramente
        for player in self.players.iter_mut() {
            player.is_ready = false;
        }

        Ok(())
    }

    /// Los asientos de la partida con cómo acabó cada uno, para el Elo.
    pub fn final_seats(&self) -> Vec<crate::elo::Seat> {
        use crate::elo::Finish;
        let Some(gs) = self.game_state.as_ref() else { return Vec::new() };
        self.seats.iter().map(|s| {
            let finish = match gs.players.iter().find(|p| p.nickname == s.nickname) {
                Some(p) => match p.finished_position {
                    Some(pos) => Finish::Placed(pos),
                    None => Finish::Unfinished(p.count_completed_sets()),
                },
                None => Finish::Left,
            };
            crate::elo::Seat { finish, ..s.clone() }
        }).collect()
    }

    /// Bloquea a un jugador tras perder una pelea.
    pub fn stun_player(&mut self, player_id: &Uuid) {
        self.stun_player_for(player_id, STUN_DURATION);
    }

    /// Bloquea durante un rato concreto. El frenesí bloquea menos que perder
    /// una pelea, y nunca acorta un bloqueo que ya estuviera corriendo.
    pub fn stun_player_for(&mut self, player_id: &Uuid, how_long: Duration) {
        if let Some(p) = self.players.iter_mut().find(|p| p.id == *player_id) {
            let hasta = Instant::now() + how_long;
            p.stunned_until = Some(match p.stunned_until {
                Some(ya) if ya > hasta => ya,
                _ => hasta,
            });
        }
    }

    /// Si sigue bloqueado, cuánto le queda. `None` si ya puede jugar.
    pub fn stun_remaining(&self, player_id: &Uuid) -> Option<Duration> {
        let until = self.players.iter()
            .find(|p| p.id == *player_id)?
            .stunned_until?;
        until.checked_duration_since(Instant::now())
    }

    /// Se le cayó la conexión en plena partida. No se le quita el sitio ni las
    /// cartas: los demás siguen jugando y él tiene `GRACE_PERIOD` para volver.
    /// Devuelve su nickname, para poder avisar a la mesa.
    pub fn mark_disconnected(&mut self, player_id: &Uuid) -> Option<String> {
        let p = self.players.iter_mut().find(|p| p.id == *player_id)?;
        p.disconnected_at = Some(Instant::now());
        p.is_ready = false;
        Some(p.nickname.clone())
    }

    /// Recupera un asiento **y sus cartas** con su secreto.
    ///
    /// Hay que reasignar el id porque la identidad de un jugador es el uuid de
    /// su socket, y al reconectar el socket es otro. Antes esto pasaba por
    /// `remove_player` + `add_player`, que es justo lo que le borraba las
    /// cartas. Devuelve el id viejo, que es el que hay que limpiar de las
    /// conexiones.
    ///
    /// Se busca por secreto y no por apodo, y **no** se exige que el servidor
    /// haya notado ya la caída: un socket muerto puede parecer vivo durante
    /// minutos, y quien vuelve no tiene por qué esperar a que se entere.
    pub fn rebind_seat(&mut self, token: &str, new_id: Uuid) -> Option<Uuid> {
        if token.is_empty() {
            return None;
        }
        let p = self.players.iter_mut()
            .find(|p| p.seat_token.as_deref() == Some(token))?;
        let old_id = p.id;
        p.id = new_id;
        p.disconnected_at = None;

        // Si votaba en una encuesta, su voto (y su derecho a votar) siguen con
        // él. Si la encuesta era por él, la cierra `run_vote`: ya volvió.
        for enc in self.encuestas.values_mut() {
            for v in enc.votantes.iter_mut().chain(enc.si.iter_mut()) {
                if *v == old_id { *v = new_id; }
            }
        }

        // Y en la votación para echar a alguien, si es parte de ella.
        if let Some(k) = self.kick.as_mut() {
            for v in k.voters.iter_mut().chain(k.yes.iter_mut()).chain([&mut k.target, &mut k.initiator]) {
                if *v == old_id { *v = new_id; }
            }
            for (v, _) in k.voter_nicks.iter_mut() {
                if *v == old_id { *v = new_id; }
            }
        }

        if let Some(game) = &mut self.game_state {
            if let Some(ps) = game.players.iter_mut().find(|ps| ps.id == old_id) {
                ps.id = new_id;
            }
            // Si estaba en una pelea, su identidad también vive ahí.
            for qte in game.active_qtes.iter_mut() {
                for (id, _) in qte.participants.iter_mut() {
                    if *id == old_id { *id = new_id; }
                }
                if let Some(clicks) = qte.clicks.remove(&old_id) {
                    qte.clicks.insert(new_id, clicks);
                }
            }
        }
        Some(old_id)
    }

    /// Cuántos siguen con conexión. Por debajo de 2 no hay partida posible.
    /// ¿Se acabó la partida? La regla de siempre (`GameState::is_finished`: el 1.º
    /// con dos jugadores, el 2.º con más) y además cuando ya no queda ninguna persona
    /// por terminar. Sin esto, 1 persona contra 3 bots que ganaba seguía esperando a
    /// que un bot cerrara el 2.º puesto (a veces nunca), sin poder volver a la sala.
    pub fn partida_terminada(&self) -> bool {
        let Some(gs) = self.game_state.as_ref() else { return false };
        let bot = |id: &Uuid| self.players.iter().any(|p| p.id == *id && p.is_bot);
        gs.is_finished() || !gs.players.iter().any(|p| p.finished_position.is_none() && !bot(&p.id))
    }

    /// ¿Hay alguna persona, aparte de `player_id`, sentada y conectada?
    pub fn otra_persona_conectada(&self, player_id: &Uuid) -> bool {
        self.players.iter().any(|p| !p.is_bot && p.id != *player_id && p.disconnected_at.is_none())
    }

    pub fn connected_count(&self) -> usize {
        self.players.iter().filter(|p| p.disconnected_at.is_none()).count()
    }

    /// Cuenta cuántos jugadores están listos
    pub fn ready_count(&self) -> usize {
        self.players.iter().filter(|p| p.is_ready).count()
    }

    /// Verifica si el lobby está lleno
    pub fn is_full(&self) -> bool {
        self.players.len() >= self.max_players as usize
    }
}

/// Alfabeto de los códigos de lobby. Excluye I, O, 0 y 1 para que nadie
/// tenga que adivinar entre caracteres parecidos al dictar un código.
pub const LOBBY_CODE_CHARSET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const LOBBY_CODE_LEN: usize = 6;

/// Valida un código con el mismo alfabeto que lo genera — un `[A-Z0-9]{6}`
/// aceptaría I/O/0/1, que nunca se generan.
pub fn is_valid_lobby_code(code: &str) -> bool {
    code.len() == LOBBY_CODE_LEN
        && code.bytes().all(|b| LOBBY_CODE_CHARSET.contains(&b))
}

/// Gestor de lobbies global
pub struct LobbyManager {
    lobbies: Arc<RwLock<HashMap<String, Lobby>>>,
    /// Un candado por sala para las transacciones (ver `LobbyManager::txn`).
    txn_locks: std::sync::Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

/// Una sala en préstamo para leerla, cambiarla y devolverla **sin que nadie
/// más la toque entretanto** (ver `LobbyManager::txn`).
///
/// Se usa como una `Lobby` (`Deref`/`DerefMut`). `commit` la devuelve y suelta
/// el candado; si se descarta sin `commit` (un `return` temprano), el candado
/// también se suelta y no se escribe nada.
pub struct LobbyTxn {
    lobby: Lobby,
    lobbies: Arc<RwLock<HashMap<String, Lobby>>>,
    _guard: OwnedMutexGuard<()>,
}

impl Deref for LobbyTxn {
    type Target = Lobby;
    fn deref(&self) -> &Lobby { &self.lobby }
}
impl DerefMut for LobbyTxn {
    fn deref_mut(&mut self) -> &mut Lobby { &mut self.lobby }
}

impl LobbyTxn {
    /// Escribe los cambios. Solo si la sala sigue existiendo: una sala cerrada
    /// entretanto no resucita.
    pub async fn commit(self) {
        let LobbyTxn { lobby, lobbies, _guard } = self;
        let mut lobbies = lobbies.write().await;
        if let Some(slot) = lobbies.get_mut(&lobby.id) {
            *slot = lobby;
        }
    }

    /// Escribe los cambios **sin soltar** la sala: el candado sigue hasta que la
    /// transacción se descarte (al acabar el bloque).
    ///
    /// Es lo que hay que usar cuando a continuación se mandan los mensajes del
    /// cambio. Si se suelta antes, dos jugadas seguidas pueden notificarse al
    /// revés —la segunda envía su aviso antes de que la primera envíe el suyo— y
    /// los clientes se quedan con el centro de la jugada VIEJA: una carta
    /// pintada que ya no existe ("no me deja coger esta carta"). Enviar dentro
    /// del candado hace que el orden de los avisos sea el de los cambios.
    ///
    /// Con la transacción abierta solo se puede mandar mensajes (`send_to_player`,
    /// `broadcast_to_lobby`) o lanzar tareas; abrir otra transacción de la misma
    /// sala se esperaría a sí mismo.
    pub async fn save(&mut self) {
        let mut lobbies = self.lobbies.write().await;
        if let Some(slot) = lobbies.get_mut(&self.lobby.id) {
            *slot = self.lobby.clone();
        }
    }

    /// Como `commit`, pero devuelve la sala escrita para seguir usándola.
    pub async fn commit_keep(self) -> Lobby {
        let LobbyTxn { lobby, lobbies, _guard } = self;
        {
            let mut lobbies = lobbies.write().await;
            if let Some(slot) = lobbies.get_mut(&lobby.id) {
                *slot = lobby.clone();
            }
        }
        lobby
    }
}

impl LobbyManager {
    pub fn new() -> Self {
        Self {
            lobbies: Arc::new(RwLock::new(HashMap::new())),
            txn_locks: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// El candado de transacciones de una sala. Siempre se coge ANTES que el de
    /// `lobbies`, y nunca dentro de otra transacción de la misma sala (un
    /// `tokio::Mutex` no es reentrante: se quedaría esperándose a sí mismo).
    async fn txn_guard(&self, lobby_id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.txn_locks.lock().unwrap_or_else(|e| e.into_inner());
            locks.entry(lobby_id.to_string()).or_default().clone()
        };
        lock.lock_owned().await
    }

    /// Lee la sala para cambiarla y devolverla. **Es la única forma de escribir
    /// una sala entera**: `get_lobby` + volcar una copia hacía que dos mensajes
    /// a la vez se pisaran —el segundo en escribir borraba lo del primero—, y
    /// así se perdió una jugada: dos personas soltaron una carta en el mismo
    /// milisegundo y una de las dos se quedó con una deuda que el servidor ya
    /// no tenía. Aquí el segundo espera a que el primero termine.
    ///
    /// Mientras se tiene la transacción solo debe hacerse trabajo síncrono y
    /// mandar mensajes (`send_to_player`): llamar a otra cosa que abra una
    /// transacción de la misma sala (`txn`, `mutate`, `join_lobby`) se queda
    /// esperando para siempre. Para cambios pequeños, `mutate`.
    pub async fn txn(&self, lobby_id: &str) -> Option<LobbyTxn> {
        let guard = self.txn_guard(lobby_id).await;
        let lobby = self.get_lobby(lobby_id).await?;
        Some(LobbyTxn { lobby, lobbies: self.lobbies.clone(), _guard: guard })
    }

    /// Genera un ID único para un lobby (código de 6 caracteres)
    fn generate_lobby_id() -> String {
        use rand::Rng;
        let mut rng = rand::thread_rng();

        (0..LOBBY_CODE_LEN)
            .map(|_| {
                let idx = rng.gen_range(0..LOBBY_CODE_CHARSET.len());
                LOBBY_CODE_CHARSET[idx] as char
            })
            .collect()
    }

    /// Crea un nuevo lobby
    pub async fn create_lobby(&self, max_players: u8, is_public: bool) -> String {
        self.reap_stale_lobbies().await;
        let mut lobbies = self.lobbies.write().await;
        // Un código repetido pisaría una sala viva: se saca otro hasta dar con uno libre.
        let lobby_id = loop {
            let id = Self::generate_lobby_id();
            if !lobbies.contains_key(&id) { break id; }
        };
        let mut lobby = Lobby::new(lobby_id.clone(), max_players);
        lobby.is_public = is_public;
        lobbies.insert(lobby_id.clone(), lobby);

        lobby_id
    }

    /// ¿Queda alguna persona sentada y conectada? Sin clonar la sala: lo
    /// preguntan los bots en cada tic.
    pub async fn hay_persona_conectada(&self, lobby_id: &str) -> bool {
        let lobbies = self.lobbies.read().await;
        lobbies.get(lobby_id)
            .is_some_and(|l| l.players.iter().any(|p| !p.is_bot && p.disconnected_at.is_none()))
    }

    /// Una copia de la sala (clonada entera: para mirar un dato, mejor una consulta propia).
    pub async fn get_lobby(&self, lobby_id: &str) -> Option<Lobby> {
        let lobbies = self.lobbies.read().await;
        lobbies.get(lobby_id).cloned()
    }

    /// Escribe una copia entera. Solo para pruebas: en el código normal se
    /// escribe con `txn` + `commit` o con `mutate`, que no se pisan entre sí.
    #[cfg(test)]
    pub async fn update_lobby(&self, lobby: Lobby) {
        let mut lobbies = self.lobbies.write().await;
        lobbies.insert(lobby.id.clone(), lobby);
    }

    /// Modifica un lobby **dentro** del candado.
    ///
    /// `get_lobby` + `update_lobby` es sacar una copia y volcarla entera, así
    /// que dos mensajes a la vez se pisan: el segundo en volcar borra lo que
    /// escribió el primero. Da igual casi siempre porque los mensajes van
    /// espaciados — menos durante una pelea, donde el rival manda un
    /// `qte_click` cada pocas decenas de milisegundos. Ceder la carta se perdía
    /// ahí: escribías `conceded_by` y el siguiente click del otro lo borraba.
    ///
    /// Úsalo para cualquier cambio pequeño que compita con otro.
    pub async fn mutate<T>(&self, lobby_id: &str, f: impl FnOnce(&mut Lobby) -> T) -> Option<T> {
        // Con el candado de las transacciones: si no, un `mutate` en mitad de
        // una transacción abierta quedaba borrado cuando ésta escribía.
        let _guard = self.txn_guard(lobby_id).await;
        let mut lobbies = self.lobbies.write().await;
        lobbies.get_mut(lobby_id).map(f)
    }

    /// Agrega un jugador a un lobby
    /// `live` son los player_id que todavía tienen socket abierto.
    ///
    /// Al recargar la página el socket nuevo puede llegar antes de que el
    /// servidor termine de limpiar el viejo, y entonces el jugador chocaba
    /// con su propio nombre ("Nickname ya en uso") y no podía volver a su
    /// sala. Si el que ocupa el nombre ya no tiene conexión, cede el sitio.
    /// A un jugador conectado no se le puede echar así.
    pub async fn join_lobby(
        &self,
        lobby_id: &str,
        player_id: Uuid,
        nickname: String,
        live: &HashSet<Uuid>,
    ) -> Result<(Lobby, bool), Fail> {
        self.join_lobby_as(lobby_id, player_id, nickname, live, false).await
    }

    /// Como `join_lobby`, pudiendo pedir entrar mirando (`Lobby::add_player_as`).
    pub async fn join_lobby_as(
        &self,
        lobby_id: &str,
        player_id: Uuid,
        nickname: String,
        live: &HashSet<Uuid>,
        spectate: bool,
    ) -> Result<(Lobby, bool), Fail> {
        let _guard = self.txn_guard(lobby_id).await;
        let mut lobbies = self.lobbies.write().await;
        let lobby = lobbies.get_mut(lobby_id)
            .ok_or_else(|| Fail::new("lobby_not_found", "Lobby no encontrado"))?;

        // Solo fuera de partida. En partida un asiento sin conexión no está
        // abandonado: está esperando a su dueño, que vuelve con su secreto
        // (`rebind_seat`), y quitárselo a quien solo comparte el apodo es
        // borrarle las cartas.
        if lobby.status != LobbyStatus::Playing {
            let abandoned: Vec<Uuid> = lobby.players.iter().chain(&lobby.spectators)
                .filter(|p| p.nickname == nickname && !live.contains(&p.id))
                .map(|p| p.id)
                .collect();
            for stale_id in abandoned {
                lobby.remove_player(&stale_id);
            }
        }

        let mirando = lobby.add_player_as(player_id, nickname, spectate)?;
        Ok((lobby.clone(), mirando))
    }

    /// Todas las salas, públicas y privadas. Para `/api/estado`.
    pub async fn all_lobbies(&self) -> Vec<Lobby> {
        self.lobbies.read().await.values().cloned().collect()
    }

    /// Salas que enseña la lista pública: todas las marcadas como públicas y con
    /// alguien sentado, en cualquier estado (en espera, empezando o jugando). A
    /// las que no tienen hueco o ya juegan se entra a mirar (`add_player_as`).
    ///
    /// Las privadas y las vacías existen igual (una vacía se guarda para que
    /// quien se cayó vuelva), solo que hay que saber su código.
    pub async fn list_available_lobbies(&self) -> Vec<Lobby> {
        let lobbies = self.lobbies.read().await;
        lobbies.values()
            .filter(|l| l.is_public && !l.players.is_empty())
            .cloned()
            .collect()
    }

    /// Para la partida rápida: la sala pública **más llena** a la que se pueda
    /// entrar. Se llenan salas antes que repartir gente entre varias medio
    /// vacías, que es como nadie llega nunca al mínimo de 2.
    pub async fn fullest_open_lobby(&self) -> Option<String> {
        let lobbies = self.lobbies.read().await;
        lobbies.values()
            .filter(|l| l.is_public && l.status == LobbyStatus::Waiting && !l.is_full())
            .max_by_key(|l| l.players.len())
            .map(|l| l.id.clone())
    }

    /// Cierra una sala del todo (deja de existir también por código).
    pub async fn remove_lobby(&self, lobby_id: &str) {
        self.lobbies.write().await.remove(lobby_id);
        self.txn_locks.lock().unwrap_or_else(|e| e.into_inner()).remove(lobby_id);
    }

    /// Recicla los lobbies que llevan vacíos más de `EMPTY_LOBBY_TTL`.
    /// Se llama al crear uno nuevo en vez de con una tarea de fondo: los
    /// lobbies vacíos no molestan a nadie, solo hay que evitar que se
    /// acumulen indefinidamente.
    async fn reap_stale_lobbies(&self) {
        let mut lobbies = self.lobbies.write().await;
        lobbies.retain(|_, lobby| match lobby.empty_since {
            Some(since) => since.elapsed() < EMPTY_LOBBY_TTL,
            None => true,
        });
        // Y los candados de las salas que ya no existen.
        self.txn_locks.lock().unwrap_or_else(|e| e.into_inner())
            .retain(|id, _| lobbies.contains_key(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_partida_acaba_cuando_no_queda_ninguna_persona_por_terminar() {
        let mut l = Lobby::new("BOTS".to_string(), 4);
        let ana = Uuid::new_v4();
        l.add_player(ana, "Ana".to_string()).unwrap();
        for i in 1..=3 {
            l.add_player(Uuid::new_v4(), format!("🤖 Bot {i}")).unwrap();
            l.players.last_mut().unwrap().is_bot = true;
        }
        l.status = LobbyStatus::Ready;
        l.start_game().unwrap();
        assert!(!l.partida_terminada(), "recién empezada");
        let gs = l.game_state.as_mut().unwrap();
        gs.find_player_mut(&ana).unwrap().finished_position = Some(1);
        gs.rankings.push(ana);
        assert!(!gs.is_finished(), "con 4 jugadores la regla de siempre pide el 2.º puesto");
        assert!(l.partida_terminada(), "pero ya no queda ninguna persona por terminar");

        // Con otra persona aún jugando, sigue.
        let mut l = Lobby::new("DOS".to_string(), 4);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        l.add_player(a, "Ana".to_string()).unwrap();
        l.add_player(b, "Beto".to_string()).unwrap();
        l.add_player(Uuid::new_v4(), "🤖 Bot 1".to_string()).unwrap();
        l.players.last_mut().unwrap().is_bot = true;
        l.status = LobbyStatus::Ready;
        l.start_game().unwrap();
        let gs = l.game_state.as_mut().unwrap();
        gs.find_player_mut(&a).unwrap().finished_position = Some(1);
        gs.rankings.push(a);
        assert!(!l.partida_terminada(), "Beto sigue jugando");
    }

    /// Una sala con estas personas (y un bot), con `caido` desconectado.
    fn sala_con_caido(nombres: &[&str], caido: &str) -> (Lobby, HashMap<String, Uuid>) {
        let mut l = Lobby::new("ENCUES".to_string(), 8);
        let mut ids = HashMap::new();
        for n in nombres {
            let id = Uuid::new_v4();
            l.add_player(id, n.to_string()).unwrap();
            ids.insert(n.to_string(), id);
        }
        let bot = Uuid::new_v4();
        l.add_player(bot, "🤖 Bot 1".to_string()).unwrap();
        l.players.last_mut().unwrap().is_bot = true;
        l.mark_disconnected(&ids[caido]);
        (l, ids)
    }

    #[test]
    fn la_encuesta_la_votan_las_personas_conectadas_y_un_no_cancela() {
        let (mut l, ids) = sala_con_caido(&["Ana", "Beto", "Daixi"], "Daixi");
        let (nick, votan) = l.abrir_encuesta(ids["Daixi"]).unwrap();
        assert_eq!((nick.as_str(), votan), ("Daixi", 2), "ni el bot ni ella votan");
        assert_eq!(l.votar(&ids["Daixi"], "Daixi", true), None, "la caída no vota");
        assert_eq!(l.votar(&ids["Ana"], "Daixi", true), Some(Voto::Si));
        assert!(!l.encuesta_completa(&ids["Daixi"]), "falta Beto");
        assert_eq!(l.votar(&ids["Beto"], "Daixi", false), Some(Voto::Cancelar));
        assert!(l.encuestas.is_empty(), "un No la cierra");
    }

    #[test]
    fn todos_si_la_completa_y_quien_se_cae_ya_no_cuenta() {
        let (mut l, ids) = sala_con_caido(&["Ana", "Beto", "Daixi"], "Daixi");
        l.abrir_encuesta(ids["Daixi"]).unwrap();
        l.votar(&ids["Ana"], "Daixi", true);
        l.mark_disconnected(&ids["Beto"]);
        assert!(l.encuesta_completa(&ids["Daixi"]), "Beto se cayó: basta con Ana");
    }

    #[test]
    fn quien_vuelve_conserva_su_voto() {
        let (mut l, ids) = sala_con_caido(&["Ana", "Beto", "Daixi"], "Daixi");
        l.abrir_encuesta(ids["Daixi"]).unwrap();
        l.votar(&ids["Ana"], "Daixi", true);
        let token = l.players.iter().find(|p| p.id == ids["Ana"]).unwrap().seat_token.clone().unwrap();
        let nueva = Uuid::new_v4();
        l.rebind_seat(&token, nueva);
        let e = &l.encuestas[&ids["Daixi"]];
        assert!(e.votantes.contains(&nueva) && e.si.contains(&nueva));
        assert_eq!(l.votar(&nueva, "Daixi", false), Some(Voto::Cancelar), "puede seguir votando con su conexión nueva");
    }

    // ── Votación para echar a alguien ──

    /// Sala en espera con estas personas por orden de llegada.
    fn sala_de(nombres: &[&str]) -> (Lobby, HashMap<String, Uuid>) {
        let mut l = Lobby::new("KICKKK".to_string(), 8);
        let mut ids = HashMap::new();
        for n in nombres {
            let id = Uuid::new_v4();
            l.add_player(id, n.to_string()).unwrap();
            ids.insert(n.to_string(), id);
        }
        (l, ids)
    }
    fn con_bot(l: &mut Lobby) -> Uuid {
        let id = Uuid::new_v4();
        l.add_player(id, "🤖 Bot".to_string()).unwrap();
        l.players.last_mut().unwrap().is_bot = true;
        id
    }

    #[test]
    fn solo_el_mas_antiguo_abre_la_votacion_y_el_bot_no_cuenta() {
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro"]);
        let bot = con_bot(&mut l);
        assert!(l.start_kick(ids["Beto"], ids["Caro"]).is_err(), "Beto no es el más antiguo");
        assert!(l.start_kick(ids["Ana"], bot).is_err(), "los bots no se votan");
        assert!(l.start_kick(ids["Ana"], ids["Ana"]).is_err(), "no se vota a uno mismo");
        assert!(l.start_kick(ids["Ana"], Uuid::new_v4()).is_err(), "ni a un desconocido");
        // Un bot sentado antes tampoco es «el más antiguo».
        let (mut l2, ids2) = sala_de(&[]);
        let b = con_bot(&mut l2);
        let ana = Uuid::new_v4();
        l2.add_player(ana, "Ana".into()).unwrap();
        assert_eq!(l2.oldest_human(), Some(ana));
        assert_ne!(l2.oldest_human(), Some(b));
        let _ = ids2;
        assert_eq!(l.start_kick(ids["Ana"], ids["Caro"]).unwrap(), None, "con Beto por votar sigue abierta");
        assert!(l.start_kick(ids["Ana"], ids["Beto"]).is_err(), "una sola votación a la vez");
    }

    #[test]
    fn un_espectador_no_se_vota_ni_vota_y_cuenta_desde_que_se_sienta() {
        let (mut l, ids) = sala_de(&["Ana", "Beto"]);
        l.status = LobbyStatus::Playing;
        let mirón = Uuid::new_v4();
        l.add_player(mirón, "Mirón".into()).unwrap();
        l.status = LobbyStatus::Waiting;
        assert!(l.start_kick(ids["Ana"], mirón).is_err(), "un espectador no se vota");
        l.promote_spectators();
        assert_eq!(l.players.last().unwrap().id, mirón, "se sienta el último: es el más nuevo");
        assert_eq!(l.oldest_human(), Some(ids["Ana"]));
        // Votan Ana y Beto, no el votado (Mirón): unanimidad entre los dos.
        l.start_kick(ids["Ana"], mirón).unwrap();
        assert_eq!(l.kick.as_ref().unwrap().voters.len(), 2);
        assert_eq!(l.kick_vote(&mirón, true), None, "el votado no vota");
    }

    #[test]
    fn unanimidad_menos_el_votado_echa_y_un_no_la_cancela() {
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro", "Dani"]);
        con_bot(&mut l);
        l.start_kick(ids["Ana"], ids["Dani"]).unwrap();
        assert_eq!(l.kick_vote(&ids["Beto"], true), Some(None), "falta Caro");
        let fin = l.kick_vote(&ids["Caro"], true).unwrap().expect("todos Sí: se cierra");
        assert_eq!((fin.result, fin.nickname.as_str()), ("expulsado", "Dani"));
        assert!(l.kick.is_none() && !l.players.iter().any(|p| p.id == ids["Dani"]), "Dani ya no está");

        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro", "Dani"]);
        l.start_kick(ids["Ana"], ids["Dani"]).unwrap();
        l.kick_vote(&ids["Beto"], true);
        let fin = l.kick_vote(&ids["Caro"], false).unwrap().expect("un No la cierra");
        assert_eq!(fin.result, "rechazado");
        assert!(l.players.iter().any(|p| p.id == ids["Dani"]), "nadie sale");
        assert_eq!(l.kick_vote(&ids["Beto"], true), None, "ya no hay votación");
        assert_eq!(l.kick_vote(&Uuid::new_v4(), true), None);
    }

    #[test]
    fn el_tiempo_sin_unanimidad_falla() {
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro"]);
        l.start_kick(ids["Ana"], ids["Caro"]).unwrap();
        assert_eq!(l.kick_tick(), None, "aún hay plazo");
        l.kick.as_mut().unwrap().desde = Instant::now() - KICK_PERIOD;
        assert_eq!(l.kick_tick().unwrap().result, "tiempo");
        assert!(l.players.iter().any(|p| p.id == ids["Caro"]));
    }

    #[test]
    fn con_dos_personas_el_iniciador_basta() {
        let (mut l, ids) = sala_de(&["Ana", "Beto"]);
        con_bot(&mut l);
        let fin = l.start_kick(ids["Ana"], ids["Beto"]).unwrap().expect("nadie más vota");
        assert_eq!(fin.result, "expulsado");
        assert_eq!(l.players.len(), 2, "quedan Ana y el bot");
    }

    #[test]
    fn solo_en_la_sala_de_espera_y_se_cancela_al_empezar() {
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro"]);
        l.start_kick(ids["Ana"], ids["Caro"]).unwrap();
        // Todos listos: arranca la partida con la votación abierta.
        for id in ids.values() { l.set_player_ready(id, true).unwrap(); }
        // Ya en la cuenta atrás (`Ready`) se cancela, sin esperar a que reparta.
        assert_eq!(l.clone().kick_tick().unwrap().result, "cancelada");
        l.start_game().unwrap();
        assert_eq!(l.kick_tick().unwrap().result, "cancelada");
        assert!(l.players.iter().any(|p| p.id == ids["Caro"]));
        assert!(l.start_kick(ids["Ana"], ids["Beto"]).is_err(), "con partida en curso no se abre");
    }

    #[test]
    fn si_se_va_alguien_se_recalcula() {
        // Se va un votante: si los que quedan ya dijeron Sí, procede.
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro", "Dani"]);
        l.start_kick(ids["Ana"], ids["Dani"]).unwrap();
        l.kick_vote(&ids["Beto"], true);
        l.remove_player(&ids["Caro"]);
        assert_eq!(l.kick_tick().unwrap().result, "expulsado");
        // Se va el votado: se cierra sin enfriamiento.
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro"]);
        l.start_kick(ids["Ana"], ids["Caro"]).unwrap();
        l.remove_player(&ids["Caro"]);
        assert_eq!(l.kick_tick().unwrap().result, "salio");
        assert!(l.kick_enfriamiento.is_empty());
        // Se va quien la abrió: se cancela.
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro"]);
        l.start_kick(ids["Ana"], ids["Caro"]).unwrap();
        l.remove_player(&ids["Ana"]);
        assert_eq!(l.kick_tick().unwrap().result, "cancelada");
        assert_eq!(l.oldest_human(), Some(ids["Beto"]), "ahora el más antiguo es Beto");
        l.start_kick(ids["Beto"], ids["Caro"]).expect("Beto puede abrir la suya");
    }

    #[test]
    fn echar_al_unico_que_no_esta_listo_abre_la_cuenta_atras() {
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro"]);
        l.set_player_ready(&ids["Ana"], true).unwrap();
        l.set_player_ready(&ids["Beto"], true).unwrap();
        assert_eq!(l.status, LobbyStatus::Waiting, "Caro no está listo");
        l.start_kick(ids["Ana"], ids["Caro"]).unwrap();
        l.kick_vote(&ids["Beto"], true).unwrap().expect("expulsado");
        assert_eq!(l.status, LobbyStatus::Ready, "quedan Ana y Beto, los dos listos");
        assert!(matches!(l.countdown_sync(), CountdownChange::Opened(_)), "arranca la cuenta atrás de siempre");
        // Y si alguien se desmarca durante la cuenta, se cancela como siempre.
        l.set_player_ready(&ids["Beto"], false).unwrap();
        assert_eq!(l.countdown_sync(), CountdownChange::Cancelled);
    }

    #[test]
    fn si_tras_echar_queda_uno_solo_no_hay_cuenta_atras() {
        let (mut l, ids) = sala_de(&["Ana", "Beto"]);
        l.set_player_ready(&ids["Ana"], true).unwrap();
        l.start_kick(ids["Ana"], ids["Beto"]).unwrap().expect("expulsado");
        assert_eq!(l.status, LobbyStatus::Waiting);
        assert_eq!(l.countdown_sync(), CountdownChange::None);
    }

    // El caso hermano: quien se va (o el bot que se quita) era el único sin marcar.
    #[test]
    fn si_se_va_el_unico_sin_marcar_queda_todo_listo() {
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro"]);
        l.set_player_ready(&ids["Ana"], true).unwrap();
        l.set_player_ready(&ids["Beto"], true).unwrap();
        l.remove_player(&ids["Caro"]);
        assert_eq!(l.status, LobbyStatus::Ready);
        assert!(matches!(l.countdown_sync(), CountdownChange::Opened(_)));
    }

    #[test]
    fn la_votacion_se_ve_con_sus_segundos_y_votos_al_entrar_tarde() {
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro"]);
        l.start_kick(ids["Ana"], ids["Caro"]).unwrap();
        l.kick.as_mut().unwrap().desde = Instant::now() - Duration::from_secs(5);
        // Beto recarga: su id cambia pero su voto y su derecho a votar siguen.
        let token = l.players[1].seat_token.clone().unwrap();
        let nuevo = Uuid::new_v4();
        l.rebind_seat(&token, nuevo);
        let k = l.kick.as_ref().unwrap();
        assert!(k.voters.contains(&nuevo) && !k.yes.contains(&nuevo));
        assert!(k.desde.elapsed() >= Duration::from_secs(5) && k.desde.elapsed() < KICK_PERIOD, "los segundos salen del instante de inicio");
        assert_eq!(l.kick_vote(&nuevo, true).unwrap().unwrap().result, "expulsado");
    }

    // En la sala de espera quien recarga deja su asiento y vuelve con otro id:
    // recupera su sitio en la votación y su voto, sin poder votar dos veces.
    #[test]
    fn quien_recarga_a_media_votacion_conserva_su_voto() {
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro", "Dani"]);
        l.start_kick(ids["Ana"], ids["Dani"]).unwrap();
        l.kick_vote(&ids["Beto"], true);
        l.remove_player(&ids["Beto"]);                       // cierra la pestaña…
        let nuevo = Uuid::new_v4();
        l.add_player(nuevo, "Beto".into()).unwrap();          // …y vuelve
        let k = l.kick.as_ref().expect("sigue abierta");
        assert!(k.voters.contains(&nuevo) && k.yes.contains(&nuevo));
        assert!(!k.voters.contains(&ids["Beto"]));
        assert_eq!(l.kick_vote(&nuevo, true), Some(None), "votar otra vez no suma: falta Caro");
        assert_eq!(l.kick.as_ref().unwrap().yes.len(), 2);
        // Otro con ese apodo cuando Beto sigue sentado no hereda nada.
        assert!(l.add_player(Uuid::new_v4(), "Beto".into()).is_err());
    }

    #[test]
    fn el_expulsado_no_vuelve_y_el_mismo_par_espera() {
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro"]);
        l.players[2].rating_key = Some("anon:caro".into());
        let token = l.players[2].seat_token.clone().unwrap();
        l.start_kick(ids["Ana"], ids["Caro"]).unwrap();
        l.kick_vote(&ids["Beto"], true).unwrap().unwrap();
        let ahora = Instant::now();
        let falta = |l: &Lobby, n, k, t, a| l.expulsion_restante(n, k, t, a);
        assert!(falta(&l, "Caro", None, None, ahora).is_some(), "por apodo");
        assert!(falta(&l, "Otro", Some("anon:caro"), None, ahora).is_some(), "por clave de Elo");
        assert!(falta(&l, "Otro", None, Some(&token), ahora).is_some(), "por el secreto de su asiento");
        assert!(falta(&l, "Beto", Some("anon:beto"), None, ahora).is_none());
        let a_los_4 = ahora + Duration::from_secs(4 * 60);
        let resto = falta(&l, "Caro", None, None, a_los_4).expect("a los 4 min sigue bloqueado");
        assert!(resto <= Duration::from_secs(60) && resto > Duration::from_secs(55), "{resto:?}");
        assert!(falta(&l, "Caro", None, None, ahora + KICK_BAN).is_none(), "a los 5 min puede volver");
        assert!(falta(&l, "Caro", Some("anon:caro"), Some(&token), ahora + KICK_BAN + Duration::from_secs(1)).is_none());
        assert!(l.rebind_seat(&token, Uuid::new_v4()).is_none(), "su asiento ya no existe");

        // Enfriamiento: una votación fallida bloquea repetir el mismo par.
        let (mut l, ids) = sala_de(&["Ana", "Beto", "Caro"]);
        l.start_kick(ids["Ana"], ids["Caro"]).unwrap();
        l.kick_vote(&ids["Beto"], false).unwrap().unwrap();
        let e = l.start_kick(ids["Ana"], ids["Caro"]).unwrap_err();
        assert!(e.text.starts_with("Espera"), "{e}");
        // Y el cliente recibe el código con los datos, sin analizar la frase.
        assert_eq!(e.code, "kick_cooldown");
        let args = e.args.as_ref().expect("lleva sus datos");
        assert_eq!(args["nick"], "Caro");
        assert!(args["secs"].as_u64().is_some_and(|s| (1..=30).contains(&s)), "{args}");
        assert!(l.start_kick(ids["Ana"], ids["Beto"]).is_ok(), "otro votado sí se puede");
        l.kick_enfriamiento[0].2 = Instant::now() - Duration::from_secs(1);
        l.kick = None;
        assert!(l.start_kick(ids["Ana"], ids["Caro"]).is_ok(), "pasado el enfriamiento, sí");
    }

    #[test]
    fn test_create_lobby() {
        let lobby = Lobby::new("TEST123".to_string(), 4);
        assert_eq!(lobby.id, "TEST123");
        assert_eq!(lobby.max_players, 4);
        assert_eq!(lobby.status, LobbyStatus::Waiting);
        assert_eq!(lobby.players.len(), 0);
    }

    #[test]
    fn test_add_player() {
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        let player_id = Uuid::new_v4();

        let result = lobby.add_player(player_id, "Player1".to_string());
        assert!(result.is_ok());
        assert_eq!(lobby.players.len(), 1);
        assert_eq!(lobby.players[0].nickname, "Player1");
    }

    // 2026-09-05: al quedarse vacío el lobby se marcaba Finished, y
    // add_player() rechaza todo lo que no esté en Waiting. Resultado: quien
    // hospedaba y se desconectaba un momento no podía volver a su sala ni
    // marcar Listo, y nadie más podía entrar con ese código — la sala moría
    // en cuanto su creador se quedaba solo y perdía la conexión.
    #[test]
    fn empty_lobby_stays_joinable() {
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        let host = Uuid::new_v4();
        lobby.add_player(host, "Host".to_string()).unwrap();

        lobby.remove_player(&host);

        assert!(lobby.players.is_empty());
        assert_eq!(lobby.status, LobbyStatus::Waiting, "un lobby vacío tiene que seguir siendo reutilizable");
        assert!(lobby.empty_since.is_some(), "hay que fechar cuándo quedó vacío para poder reciclarlo");
        assert!(lobby.add_player(Uuid::new_v4(), "Host".to_string()).is_ok());
        assert!(lobby.empty_since.is_none(), "al volver a entrar alguien deja de estar vacío");
    }

    #[tokio::test]
    async fn rejoin_reclaims_an_abandoned_seat_but_never_a_live_one() {
        let manager = LobbyManager::new();
        let lobby_id = manager.create_lobby(4, true).await;
        let ghost = Uuid::new_v4();
        let alive = Uuid::new_v4();
        let no_one = HashSet::new();
        manager.join_lobby(&lobby_id, ghost, "Ana".to_string(), &no_one).await.unwrap();
        manager.join_lobby(&lobby_id, alive, "Beto".to_string(), &no_one).await.unwrap();

        // Solo `alive` conserva socket: Ana recargó la página.
        let live: HashSet<Uuid> = [alive].into_iter().collect();

        let reconnected = Uuid::new_v4();
        let (lobby, _) = manager.join_lobby(&lobby_id, reconnected, "Ana".to_string(), &live).await
            .expect("volver a entrar con el propio nombre tras recargar");
        assert_eq!(lobby.players.len(), 2, "Ana recupera su sitio en vez de duplicarse");
        assert!(lobby.players.iter().any(|p| p.id == reconnected));
        assert!(!lobby.players.iter().any(|p| p.id == ghost));

        // A alguien que sigue conectado no se le puede quitar el sitio.
        let impostor = Uuid::new_v4();
        let live: HashSet<Uuid> = [alive, reconnected].into_iter().collect();
        assert!(manager.join_lobby(&lobby_id, impostor, "Beto".to_string(), &live).await.is_err());
    }

    /// El fallo del botón de ceder la carta, en pequeño: mientras tú te rindes,
    /// el rival está machacando clicks. Cada click leía una copia de la sala y
    /// la volcaba entera, así que el primer click posterior a tu rendición la
    /// borraba y la pelea seguía como si nada.
    #[tokio::test]
    async fn a_click_does_not_undo_a_concession() {
        let manager = LobbyManager::new();
        let lobby_id = manager.create_lobby(4, true).await;
        let ana = Uuid::new_v4();
        let beto = Uuid::new_v4();
        manager.join_lobby(&lobby_id, ana, "Ana".to_string(), &HashSet::new()).await.unwrap();
        manager.join_lobby(&lobby_id, beto, "Beto".to_string(), &HashSet::new()).await.unwrap();
        manager.mutate(&lobby_id, |l| {
            l.status = LobbyStatus::Ready;
            l.start_game().unwrap();
            l.game_state.as_mut().unwrap().active_qtes.push(crate::game::QteState {
                participants: vec![(ana, "Ana".into()), (beto, "Beto".into())],
                card_id: 7,
                clicks: std::collections::HashMap::new(),
                conceded_by: None,
            });
        }).await.unwrap();

        // Ana cede, y Beto sigue machacando: los dos pasan por `mutate`, que es
        // lo que hacen los manejadores de verdad.
        manager.mutate(&lobby_id, |l| {
            l.game_state.as_mut().unwrap().active_qtes[0].conceded_by = Some(ana);
        }).await.unwrap();
        for _ in 0..5 {
            manager.mutate(&lobby_id, |l| {
                let q = &mut l.game_state.as_mut().unwrap().active_qtes[0];
                *q.clicks.entry(beto).or_insert(0) += 1;
            }).await.unwrap();
        }

        let qte = manager.get_lobby(&lobby_id).await.unwrap()
            .game_state.unwrap().active_qtes.remove(0);
        assert_eq!(qte.conceded_by, Some(ana),
                   "los clicks del rival borraron la rendición");
        assert_eq!(qte.clicks.get(&beto), Some(&5), "y sus clicks siguen contando");
    }

    /// Y por qué no vale `get_lobby` + `update_lobby` para esto: deja claro,
    /// con la secuencia exacta, que volcar una copia entera borra lo que otro
    /// escribió mientras tanto. Si algún día alguien vuelve a ese patrón en el
    /// camino de la pelea, esto explica lo que va a pasar.
    #[tokio::test]
    async fn writing_back_a_whole_clone_loses_concurrent_changes() {
        let manager = LobbyManager::new();
        let lobby_id = manager.create_lobby(4, true).await;
        manager.join_lobby(&lobby_id, Uuid::new_v4(), "Ana".to_string(), &HashSet::new())
            .await.unwrap();

        let copia = manager.get_lobby(&lobby_id).await.unwrap();   // copia vieja
        manager.mutate(&lobby_id, |l| l.max_players = 7).await.unwrap();
        manager.update_lobby(copia).await;                         // se vuelca encima

        assert_ne!(manager.get_lobby(&lobby_id).await.unwrap().max_players, 7,
                   "si esto deja de perderse, `mutate` ya no hace falta");
    }

    /// Una sala con dos jugadores y la partida ya en marcha.
    fn playing_lobby() -> (Lobby, Uuid, Uuid) {
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        lobby.add_player(a, "Ana".to_string()).unwrap();
        lobby.add_player(b, "Beto".to_string()).unwrap();
        lobby.set_player_ready(&a, true).unwrap();
        lobby.set_player_ready(&b, true).unwrap();
        lobby.start_game().unwrap();
        (lobby, a, b)
    }

    // Llegar tarde ya no es un error: se entra a mirar.
    #[test]
    fn joining_a_running_match_makes_you_a_spectator() {
        let (mut lobby, _, _) = playing_lobby();
        let mirón = Uuid::new_v4();

        assert_eq!(lobby.add_player(mirón, "Caro".to_string()), Ok(true),
                   "con la partida en curso se entra mirando");
        assert!(lobby.is_spectator(&mirón));
        assert_eq!(lobby.players.len(), 2, "el mirón NO se sienta a la mesa");
        assert_eq!(lobby.game_state.as_ref().unwrap().players.len(), 2,
                   "ni entra en la partida: el mazo ya está repartido");
    }

    // Lo que hace peligroso meter espectadores en `players`: cuentan para el
    // aforo y para el "todos listos", y arrancarían partidas que no deben.
    #[test]
    fn spectators_count_for_nothing() {
        let mut lobby = Lobby::new("TEST123".to_string(), 2);
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        lobby.add_player(a, "Ana".to_string()).unwrap();
        lobby.add_player(b, "Beto".to_string()).unwrap();
        lobby.set_player_ready(&a, true).unwrap();
        lobby.set_player_ready(&b, true).unwrap();
        lobby.start_game().unwrap();

        lobby.add_player(Uuid::new_v4(), "Caro".to_string()).unwrap();
        assert!(lobby.is_full(), "el aforo lo marcan los jugadores, no los mirones");
        assert_eq!(lobby.ready_count(), 0, "un mirón no cuenta como listo");
    }

    // Si no, se quedarían mirando para siempre una sala que ya no juega.
    #[test]
    fn spectators_sit_down_when_the_match_ends() {
        let (mut lobby, _, _) = playing_lobby();
        let mirón = Uuid::new_v4();
        lobby.add_player(mirón, "Caro".to_string()).unwrap();

        lobby.status = LobbyStatus::Waiting;
        assert_eq!(lobby.promote_spectators(), vec![mirón], "hay sitio para los tres: se sienta");
        assert!(!lobby.is_spectator(&mirón));
        let sentado = lobby.players.iter().find(|p| p.id == mirón).unwrap();
        assert!(sentado.seat_token.is_some(), "y con el asiento, su secreto");
    }

    // La mesa llena manda: no se echa a nadie para hacerle sitio a un mirón.
    // Pero tampoco se le echa a él: se queda en la sala esperando hueco.
    #[test]
    fn spectators_with_no_seat_wait_in_the_room() {
        let mut lobby = Lobby::new("TEST123".to_string(), 2);
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        lobby.add_player(a, "Ana".to_string()).unwrap();
        lobby.add_player(b, "Beto".to_string()).unwrap();
        lobby.set_player_ready(&a, true).unwrap();
        lobby.set_player_ready(&b, true).unwrap();
        lobby.start_game().unwrap();
        let (c, d) = (Uuid::new_v4(), Uuid::new_v4());
        lobby.add_player(c, "Caro".to_string()).unwrap();
        lobby.add_player(d, "Dani".to_string()).unwrap();

        lobby.status = LobbyStatus::Waiting;
        assert!(lobby.promote_spectators().is_empty(), "la mesa está llena: nadie se sienta");
        assert_eq!(lobby.players.len(), 2, "y nadie sale para hacerles sitio");
        assert!(lobby.is_spectator(&c) && lobby.is_spectator(&d), "siguen en la sala, esperando");
        assert!(lobby.spectators.iter().all(|s| s.seat_token.is_none()), "sin asiento no hay secreto");

        // Se va uno: se sienta el primero que esperaba, y el otro sigue esperando.
        lobby.remove_player(&a);
        assert_eq!(lobby.promote_spectators(), vec![c]);
        assert!(lobby.is_spectator(&d) && !lobby.is_spectator(&c));
        // Se va otro: ahora el segundo.
        lobby.remove_player(&b);
        assert_eq!(lobby.promote_spectators(), vec![d]);
        assert!(lobby.spectators.is_empty());
    }

    #[test]
    fn the_status_name_is_playing_only_while_a_match_runs() {
        let (mut lobby, _, _) = playing_lobby();
        assert_eq!(lobby.status_name(), "playing");
        lobby.status = LobbyStatus::Waiting;
        assert_eq!(lobby.status_name(), "waiting");
        lobby.status = LobbyStatus::Ready;
        assert_eq!(lobby.status_name(), "starting", "todos listos: la cuenta atrás está abierta");
    }

    // La lista de «Unirse» enseña las salas públicas en partida (para mirarlas)
    // además de las abiertas; nunca las privadas ni las vacías.
    #[tokio::test]
    async fn the_public_list_shows_running_matches_to_watch() {
        let manager = LobbyManager::new();
        let no_one = HashSet::new();
        let ids: Vec<String> = {
            let mut v = Vec::new();
            for _ in 0..5 { v.push(manager.create_lobby(2, true).await); }
            v
        };
        let (espera, en_curso, privada, llena, vacia) = (&ids[0], &ids[1], &ids[2], &ids[3], &ids[4]);
        let empezando = &manager.create_lobby(2, true).await;
        manager.join_lobby(espera, Uuid::new_v4(), "Ana".into(), &no_one).await.unwrap();
        for id in [en_curso, privada, llena, empezando] {
            manager.join_lobby(id, Uuid::new_v4(), "A".into(), &no_one).await.unwrap();
            manager.join_lobby(id, Uuid::new_v4(), "B".into(), &no_one).await.unwrap();
        }
        manager.mutate(empezando, |l| {
            for p in l.players.iter_mut() { p.is_ready = true; }
            l.status = LobbyStatus::Ready;
        }).await.unwrap();
        // `llena` sigue en espera pero sin sitio; `en_curso` y `privada` arrancan.
        for id in [en_curso, privada] {
            manager.mutate(id, |l| {
                for p in l.players.iter_mut() { p.is_ready = true; }
                l.status = LobbyStatus::Ready;
                l.start_game().unwrap();
            }).await.unwrap();
        }
        manager.mutate(privada, |l| l.is_public = false).await.unwrap();

        let lista = manager.list_available_lobbies().await;
        let en = |id: &String| lista.iter().any(|l| &l.id == id);
        assert!(en(espera), "una sala en espera con sitio sale, como siempre");
        assert!(en(en_curso), "una partida pública en curso sale, para mirarla");
        assert!(!en(privada), "una partida privada no sale: solo con código");
        assert!(en(llena), "una sala en espera llena sale: se entra a mirar");
        assert!(en(empezando), "con la cuenta atrás abierta también sale");
        assert!(!en(vacia), "una sala vacía no sale");
        let estado = |id: &String| lista.iter().find(|l| &l.id == id).unwrap().status_name();
        assert_eq!(estado(en_curso), "playing");
        assert_eq!(estado(empezando), "starting");
        assert_eq!(estado(espera), "waiting");
        assert_eq!(estado(llena), "waiting");
    }

    /// Dos sentados (Ana, Beto) en una sala de `max` plazas.
    fn mesa(max: u8) -> (Lobby, Uuid, Uuid) {
        let mut lobby = Lobby::new("TEST123".to_string(), max);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        lobby.add_player(a, "Ana".to_string()).unwrap();
        lobby.add_player(b, "Beto".to_string()).unwrap();
        (lobby, a, b)
    }

    #[test]
    fn asking_to_spectate_with_room_left_watches_without_cutting_the_countdown() {
        let (mut lobby, a, b) = mesa(4);
        lobby.set_player_ready(&a, true).unwrap();
        lobby.set_player_ready(&b, true).unwrap();
        assert_eq!(lobby.status, LobbyStatus::Ready);

        let c = Uuid::new_v4();
        assert_eq!(lobby.add_player_as(c, "Caro".into(), true), Ok(true));
        assert!(lobby.is_spectator(&c));
        assert!(!lobby.spectators[0].want_seat, "mira por gusto: no espera plaza");
        assert_eq!(lobby.status, LobbyStatus::Ready, "mirar no corta la cuenta atrás");
        // En cambio, entrar a jugar sí la corta.
        assert_eq!(lobby.add_player_as(Uuid::new_v4(), "Dani".into(), false), Ok(false));
        assert_eq!(lobby.status, LobbyStatus::Waiting);
    }

    #[test]
    fn joining_a_full_room_queues_you_instead_of_failing() {
        let (mut lobby, _, _) = mesa(2);
        let c = Uuid::new_v4();
        assert_eq!(lobby.add_player_as(c, "Caro".into(), false), Ok(true));
        assert!(lobby.spectators[0].want_seat, "en cola");
        // Y con partida en marcha, también en cola aunque pida mirar.
        let (mut en_juego, _, _) = playing_lobby();
        assert_eq!(en_juego.add_player_as(Uuid::new_v4(), "Caro".into(), true), Ok(true));
        assert!(en_juego.spectators[0].want_seat);
    }

    #[test]
    fn a_player_can_step_aside_and_a_volunteer_does_not_sit_alone() {
        let (mut lobby, a, b) = mesa(2);
        lobby.set_player_ready(&a, true).unwrap();
        lobby.set_player_ready(&b, true).unwrap();
        assert_eq!(lobby.status, LobbyStatus::Ready);

        assert_eq!(lobby.set_spectator(&a, true), Ok(true));
        assert!(lobby.is_spectator(&a) && lobby.players.len() == 1);
        let ana = &lobby.spectators[0];
        assert!(ana.seat_token.is_none() && !ana.is_ready && !ana.want_seat);
        assert_eq!(lobby.status, LobbyStatus::Waiting, "se corta la cuenta atrás");
        assert_eq!(lobby.countdown_sync(), CountdownChange::None, "y no se reabre sola");
        assert_eq!(lobby.set_player_ready(&b, true).map(|_| lobby.status.clone()), Ok(LobbyStatus::Waiting));

        // Hay hueco y es voluntaria: no se sienta sola, ni al acabar una partida.
        assert!(lobby.promote_spectators().is_empty());
        assert_eq!(lobby.set_spectator(&a, true), Ok(false), "idempotente");

        // Pide jugar: hay hueco, se sienta ya con secreto nuevo y sin listo.
        assert_eq!(lobby.set_spectator(&a, false), Ok(true));
        let ana = lobby.players.iter().find(|p| p.id == a).unwrap();
        assert!(ana.seat_token.is_some() && !ana.is_ready);
        assert_eq!(lobby.set_spectator(&a, false), Ok(false), "idempotente");
        assert_eq!(lobby.set_spectator(&Uuid::new_v4(), true), Err(Fail::new("player_not_found", "Jugador no encontrado")));
    }

    #[test]
    fn leaving_the_table_gives_the_seat_to_the_queue_but_not_to_other_volunteers() {
        let (mut lobby, a, b) = mesa(2);
        let (cola, mirón) = (Uuid::new_v4(), Uuid::new_v4());
        lobby.add_player_as(mirón, "Mirón".into(), true).unwrap();
        lobby.add_player_as(cola, "Cola".into(), false).unwrap();   // llena: en cola
        assert!(lobby.is_spectator(&cola));

        lobby.set_spectator(&a, true).unwrap();
        assert!(!lobby.is_spectator(&cola), "el hueco es de quien esperaba");
        assert!(lobby.is_spectator(&mirón) && lobby.is_spectator(&a));
        assert!(lobby.players.iter().any(|p| p.id == b));
    }

    #[test]
    fn a_spectator_asking_to_play_without_room_queues_and_can_leave_the_queue() {
        // Sin hueco.
        let (mut lobby, _, _) = mesa(2);
        let c = Uuid::new_v4();
        lobby.add_player_as(c, "Caro".into(), true).unwrap();
        assert!(!lobby.spectators[0].want_seat);
        assert_eq!(lobby.set_spectator(&c, false), Ok(true));
        assert!(lobby.is_spectator(&c) && lobby.spectators[0].want_seat, "en cola");
        assert_eq!(lobby.set_spectator(&c, false), Ok(false), "idempotente");
        assert_eq!(lobby.set_spectator(&c, true), Ok(true), "sale de la cola");
        assert!(!lobby.spectators[0].want_seat);

        // Con partida en marcha, hay hueco pero no se sienta: espera a la próxima.
        let (mut en_juego, _, _) = playing_lobby();
        let d = Uuid::new_v4();
        en_juego.add_player_as(d, "Dani".into(), true).unwrap();
        en_juego.spectators[0].want_seat = false;
        assert_eq!(en_juego.set_spectator(&d, false), Ok(true));
        assert!(en_juego.is_spectator(&d) && en_juego.spectators[0].want_seat);
        en_juego.status = LobbyStatus::Waiting;
        assert_eq!(en_juego.promote_spectators(), vec![d], "al acabar la partida, se sienta");
    }

    #[test]
    fn a_player_cannot_become_a_spectator_during_a_match() {
        let (mut lobby, a, _) = playing_lobby();
        assert!(lobby.set_spectator(&a, true).is_err());
        assert_eq!(lobby.players.len(), 2);
        assert_eq!(lobby.game_state.as_ref().unwrap().players.len(), 2);
        assert_eq!(lobby.set_spectator(&a, false), Ok(false), "sentado ya, pedir jugar no hace nada");
    }

    #[test]
    fn the_last_player_stepping_aside_leaves_a_room_with_a_watcher_not_an_empty_one() {
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        let a = Uuid::new_v4();
        lobby.add_player(a, "Ana".to_string()).unwrap();
        lobby.set_spectator(&a, true).unwrap();
        assert!(lobby.players.is_empty() && lobby.empty_since.is_none());
        // Y al irse ella, la sala sí queda vacía.
        lobby.remove_player(&a);
        assert!(lobby.empty_since.is_some());
    }

    // Salir mirando no es abandonar: no hay cartas que retirar ni a quien
    // esperar, así que la partida ni se entera.
    #[test]
    fn a_spectator_leaving_does_not_touch_the_match() {
        let (mut lobby, _, _) = playing_lobby();
        let mirón = Uuid::new_v4();
        lobby.add_player(mirón, "Caro".to_string()).unwrap();

        assert_eq!(lobby.remove_player(&mirón), Some("Caro".to_string()));
        assert!(lobby.spectators.is_empty());
        assert_eq!(lobby.status, LobbyStatus::Playing, "la partida sigue");
        assert_eq!(lobby.game_state.as_ref().unwrap().players.len(), 2);
    }

    // Perder una pelea bloquea unos segundos. Es el único aviso de que has
    // perdido —no hay texto—, así que tiene que aplicarse de verdad en el
    // servidor y no solo pintarse en el cliente.
    #[test]
    fn losing_a_fight_stuns_only_the_loser() {
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        let winner = Uuid::new_v4();
        let loser = Uuid::new_v4();
        lobby.add_player(winner, "Ana".to_string()).unwrap();
        lobby.add_player(loser, "Beto".to_string()).unwrap();

        assert!(lobby.stun_remaining(&loser).is_none(), "nadie empieza bloqueado");

        lobby.stun_player(&loser);

        let left = lobby.stun_remaining(&loser).expect("el perdedor queda bloqueado");
        assert!(left <= STUN_DURATION && left > Duration::from_millis(500));
        assert!(lobby.stun_remaining(&winner).is_none(), "al ganador no se le bloquea");
    }

    #[test]
    fn an_unknown_player_is_never_stunned() {
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        lobby.add_player(Uuid::new_v4(), "Ana".to_string()).unwrap();
        // Que no entre en pánico ni bloquee a nadie por un id que no existe.
        lobby.stun_player(&Uuid::new_v4());
        assert!(lobby.stun_remaining(&Uuid::new_v4()).is_none());
    }

    // Lo que motivó todo el mecanismo de abandono: al caerse la conexión en
    // plena partida, el jugador NO pierde sus cartas. Antes se le quitaba del
    // game_state y con él sus 24 cartas, y como cada prenda tiene exactamente
    // 4, eso dejaba ~20 prendas imposibles de completar para los que seguían.
    #[test]
    fn a_disconnect_keeps_the_seat_and_the_cards() {
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        let ana = Uuid::new_v4();
        let beto = Uuid::new_v4();
        lobby.add_player(ana, "Ana".to_string()).unwrap();
        lobby.add_player(beto, "Beto".to_string()).unwrap();
        lobby.set_player_ready(&ana, true).unwrap();
        lobby.set_player_ready(&beto, true).unwrap();
        lobby.start_game().unwrap();

        let cards_before = lobby.game_state.as_ref().unwrap()
            .players.iter().find(|p| p.id == ana).unwrap().sets;

        assert_eq!(lobby.mark_disconnected(&ana).as_deref(), Some("Ana"));
        assert_eq!(lobby.connected_count(), 1, "Ana ya no cuenta como conectada");
        assert_eq!(lobby.players.len(), 2, "pero su sitio sigue ahí");
        assert!(lobby.game_state.is_some(), "la partida no se cancela");

        // Vuelve con otro socket, así que con otro uuid, y con su secreto.
        let ana_again = Uuid::new_v4();
        let token = lobby.players.iter().find(|p| p.id == ana).unwrap()
            .seat_token.clone().expect("quien se sienta tiene secreto");
        let old = lobby.rebind_seat(&token, ana_again).expect("recupera su sitio");
        assert_eq!(old, ana);
        assert_eq!(lobby.connected_count(), 2);

        let ps = lobby.game_state.as_ref().unwrap()
            .players.iter().find(|p| p.id == ana_again)
            .expect("el PlayerState se reasigna al uuid nuevo");
        assert_eq!(ps.sets, cards_before, "sus cartas siguen siendo las mismas");
        assert!(!lobby.players.iter().any(|p| p.id == ana), "el uuid viejo no se queda");
    }

    // Lo que esto protege: antes `list_available_lobbies` devolvía TODAS las
    // salas en espera, así que la sala que compartes por QR con tus amigos
    // habría salido en la lista pública para cualquiera.
    #[tokio::test]
    async fn a_private_lobby_never_shows_in_the_public_list() {
        let manager = LobbyManager::new();
        let no_one = HashSet::new();
        let open = manager.create_lobby(4, true).await;
        let secret = manager.create_lobby(4, false).await;
        manager.join_lobby(&open, Uuid::new_v4(), "Ana".to_string(), &no_one).await.unwrap();
        manager.join_lobby(&secret, Uuid::new_v4(), "Beto".to_string(), &no_one).await.unwrap();

        let listed: Vec<String> = manager.list_available_lobbies().await
            .into_iter().map(|l| l.id).collect();

        assert!(listed.contains(&open));
        assert!(!listed.contains(&secret), "una sala privada no se anuncia");
        // Pero sigue existiendo: con el código se entra igual.
        assert!(manager.get_lobby(&secret).await.is_some());
    }

    // 2026-09-28, visto en beta: el bot recibía un LobbyUpdate, esperaba
    // 400 ms y mandaba SetReady; si la partida empezaba en esa espera, el
    // SetReady llegaba con la sala en Playing y la devolvía a Waiting. La
    // partida seguía, pero la sala volvía a anunciarse como abierta, la
    // grabación se cerraba como "abandoned" y las desconexiones dejaban de
    // tratarse como caídas en partida.
    #[test]
    fn set_ready_during_a_match_changes_nothing() {
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        let ana = Uuid::new_v4();
        let bot = Uuid::new_v4();
        lobby.add_player(ana, "Ana".to_string()).unwrap();
        lobby.add_player(bot, "Bot".to_string()).unwrap();
        lobby.set_player_ready(&ana, true).unwrap();
        lobby.set_player_ready(&bot, true).unwrap();
        lobby.start_game().unwrap();
        assert_eq!(lobby.status, LobbyStatus::Playing);

        assert!(lobby.set_player_ready(&bot, true).is_err(), "en partida no hay nada que marcar");
        assert!(lobby.set_player_ready(&ana, false).is_err());
        assert_eq!(lobby.status, LobbyStatus::Playing, "la partida sigue siendo una partida");
    }

    // El Elo cuenta a todos los que se sentaron: quien terminó por su puesto,
    // quien no por sus sets, y quien se fue a mitad al final — aunque ya no
    // esté en `players`.
    #[test]
    fn final_seats_cover_everyone_who_sat_down() {
        use crate::elo::Finish;
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        let (ana, beto, caro, bot) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for (id, n) in [(ana, "Ana"), (beto, "Beto"), (caro, "Caro"), (bot, "Bot")] {
            lobby.add_player(id, n.to_string()).unwrap();
        }
        lobby.players[0].rating_key = Some("anon:x".into());
        lobby.players[3].is_bot = true;
        lobby.players[3].bot_level = Some(crate::bot::Difficulty::Hard);
        for id in [ana, beto, caro, bot] {
            lobby.set_player_ready(&id, true).unwrap();
        }
        lobby.start_game().unwrap();

        lobby.game_state.as_mut().unwrap().find_player_mut(&ana).unwrap().finished_position = Some(1);
        lobby.remove_player(&caro);   // se fue a mitad

        let seats = lobby.final_seats();
        assert_eq!(seats.len(), 4, "Caro también cuenta");
        let de = |n: &str| seats.iter().find(|s| s.nickname == n).unwrap();
        assert_eq!(de("Ana").finish, Finish::Placed(1));
        assert_eq!(de("Ana").key.as_deref(), Some("anon:x"));
        assert!(matches!(de("Beto").finish, Finish::Unfinished(_)));
        assert_eq!(de("Caro").finish, Finish::Left);
        assert_eq!(de("Bot").bot, Some(crate::bot::Difficulty::Hard));
        assert_eq!(crate::elo::pool(&seats), crate::elo::Pool::Fun);
    }

    // Una sala vacía se guarda un rato para que quien se cayó vuelva con el
    // código, pero anunciarla en la lista pública es invitar a entrar a una
    // sala donde no hay nadie.
    #[tokio::test]
    async fn an_empty_lobby_is_kept_but_not_listed() {
        let manager = LobbyManager::new();
        let no_one = HashSet::new();
        let id = manager.create_lobby(4, true).await;
        let ana = Uuid::new_v4();
        manager.join_lobby(&id, ana, "Ana".to_string(), &no_one).await.unwrap();
        assert_eq!(manager.list_available_lobbies().await.len(), 1);

        let mut lobby = manager.get_lobby(&id).await.unwrap();
        lobby.remove_player(&ana);
        manager.update_lobby(lobby).await;

        assert!(manager.list_available_lobbies().await.is_empty(), "vacía: fuera de la lista");
        assert!(manager.get_lobby(&id).await.is_some(), "pero se puede volver con el código");
    }

    #[tokio::test]
    async fn quick_match_fills_the_busiest_room_first() {
        // Repartir gente entre salas medio vacías es como nadie llega nunca a
        // los 2 jugadores que hacen falta para empezar.
        let manager = LobbyManager::new();
        let no_one = HashSet::new();
        let quiet = manager.create_lobby(4, true).await;
        let busy = manager.create_lobby(4, true).await;
        manager.join_lobby(&busy, Uuid::new_v4(), "Ana".to_string(), &no_one).await.unwrap();
        manager.join_lobby(&busy, Uuid::new_v4(), "Beto".to_string(), &no_one).await.unwrap();
        manager.join_lobby(&quiet, Uuid::new_v4(), "Cris".to_string(), &no_one).await.unwrap();

        assert_eq!(manager.fullest_open_lobby().await.as_deref(), Some(busy.as_str()));

        // Y una privada nunca se ofrece para partida rápida.
        let manager = LobbyManager::new();
        manager.create_lobby(4, false).await;
        assert!(manager.fullest_open_lobby().await.is_none());
        let _ = quiet;
    }

    // 2026-09-30, beta: tras un corte de red el servidor tardó ~100 s en notar
    // que la conexión vieja había muerto, y mientras tanto cada reintento de la
    // misma persona chocaba con su propio apodo. El asiento se recupera con el
    // secreto, no con el apodo, y no hace falta que el servidor ya se haya
    // enterado de la caída.
    #[test]
    fn a_seat_is_taken_back_with_its_secret_even_if_the_old_socket_looks_alive() {
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        let (ana, beto) = (Uuid::new_v4(), Uuid::new_v4());
        lobby.add_player(ana, "Ana".to_string()).unwrap();
        lobby.add_player(beto, "Beto".to_string()).unwrap();
        let token = lobby.players[0].seat_token.clone().unwrap();

        // Sin `mark_disconnected`: para el servidor Ana sigue conectada.
        let nuevo = Uuid::new_v4();
        assert_eq!(lobby.rebind_seat(&token, nuevo), Some(ana));
        assert_eq!(lobby.players[0].id, nuevo);
        assert_eq!(lobby.players[0].nickname, "Ana");
        // El uuid viejo ya no es de nadie: su cierre posterior no toca nada.
        assert!(lobby.mark_disconnected(&ana).is_none());
        assert!(lobby.remove_player(&ana).is_none());
    }

    #[test]
    fn a_nickname_is_not_a_key() {
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        let ana = Uuid::new_v4();
        lobby.add_player(ana, "Ana".to_string()).unwrap();

        // Ni con el apodo, ni con un secreto inventado, ni vacío.
        assert!(lobby.rebind_seat("Ana", Uuid::new_v4()).is_none());
        assert!(lobby.rebind_seat(&new_seat_token(), Uuid::new_v4()).is_none());
        assert!(lobby.rebind_seat("", Uuid::new_v4()).is_none());
        assert_eq!(lobby.players[0].id, ana, "el asiento no se movió");
    }

    #[test]
    fn every_seat_has_its_own_secret_and_spectators_have_none() {
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        lobby.add_player(Uuid::new_v4(), "Ana".to_string()).unwrap();
        lobby.add_player(Uuid::new_v4(), "Beto".to_string()).unwrap();
        let (a, b) = (lobby.players[0].seat_token.clone().unwrap(), lobby.players[1].seat_token.clone().unwrap());
        assert_ne!(a, b);
        assert_eq!(a.len(), 32, "128 bits en hexadecimal");

        lobby.set_player_ready(&lobby.players[0].id.clone(), true).unwrap();
        lobby.set_player_ready(&lobby.players[1].id.clone(), true).unwrap();
        lobby.start_game().unwrap();
        let mirón = Uuid::new_v4();
        assert_eq!(lobby.add_player(mirón, "Caro".to_string()), Ok(true));
        assert!(lobby.spectators[0].seat_token.is_none(), "un mirón no tiene asiento que recuperar");
    }

    // La expulsión por apodo de un asiento "sin conexión" es para una sala en
    // espera. En partida ese asiento espera a su dueño con las cartas dentro.
    #[tokio::test]
    async fn in_a_match_a_namesake_does_not_evict_a_dropped_seat() {
        let manager = LobbyManager::new();
        let id = manager.create_lobby(4, true).await;
        let (ana, beto) = (Uuid::new_v4(), Uuid::new_v4());
        let todos: HashSet<Uuid> = [ana, beto].into_iter().collect();
        manager.join_lobby(&id, ana, "Ana".to_string(), &todos).await.unwrap();
        manager.join_lobby(&id, beto, "Beto".to_string(), &todos).await.unwrap();
        manager.mutate(&id, |l| {
            l.set_player_ready(&ana, true).unwrap();
            l.set_player_ready(&beto, true).unwrap();
            l.start_game().unwrap();
            l.mark_disconnected(&ana);
        }).await.unwrap();

        // Ana ya no tiene conexión (no está en `live`), y alguien más escribe «Ana».
        let solo_beto: HashSet<Uuid> = [beto].into_iter().collect();
        let intruso = manager.join_lobby(&id, Uuid::new_v4(), "Ana".to_string(), &solo_beto).await;
        assert!(intruso.is_err(), "el apodo sigue siendo de Ana");
        let lobby = manager.get_lobby(&id).await.unwrap();
        assert!(lobby.players.iter().any(|p| p.id == ana), "su asiento sigue ahí");
        assert!(lobby.game_state.as_ref().unwrap().players.iter().any(|p| p.id == ana),
                "y sus cartas también");
    }

    // En espera el asiento abandonado sí cede el apodo (recarga con el socket
    // nuevo llegando antes de que el servidor limpie el viejo).
    #[tokio::test]
    async fn while_waiting_an_abandoned_seat_still_yields_its_nickname() {
        let manager = LobbyManager::new();
        let id = manager.create_lobby(4, true).await;
        let vieja = Uuid::new_v4();
        let ninguna = HashSet::new();
        manager.join_lobby(&id, vieja, "Ana".to_string(), &ninguna).await.unwrap();
        assert!(manager.join_lobby(&id, Uuid::new_v4(), "Ana".to_string(), &ninguna).await.is_ok());
    }

    #[test]
    fn test_lobby_full() {
        let mut lobby = Lobby::new("TEST123".to_string(), 2);

        lobby.add_player(Uuid::new_v4(), "Player1".to_string()).unwrap();
        lobby.add_player(Uuid::new_v4(), "Player2".to_string()).unwrap();

        assert!(lobby.is_full());

        // Ya no es un error: el tercero entra mirando, en cola.
        let result = lobby.add_player(Uuid::new_v4(), "Player3".to_string());
        assert_eq!(result, Ok(true));
        assert!(lobby.is_full());
    }

    #[test]
    fn test_ready_status() {
        let mut lobby = Lobby::new("TEST123".to_string(), 2);
        let player1_id = Uuid::new_v4();
        let player2_id = Uuid::new_v4();

        lobby.add_player(player1_id, "Player1".to_string()).unwrap();
        lobby.add_player(player2_id, "Player2".to_string()).unwrap();

        assert_eq!(lobby.status, LobbyStatus::Waiting);

        lobby.set_player_ready(&player1_id, true).unwrap();
        assert_eq!(lobby.status, LobbyStatus::Waiting);

        lobby.set_player_ready(&player2_id, true).unwrap();
        assert_eq!(lobby.status, LobbyStatus::Ready);
    }

    // Los errores que llegan a pantalla llevan un código estable y sus datos: el
    // cliente los traduce sin leer la frase en español.
    #[test]
    fn user_facing_failures_carry_a_code_and_their_data() {
        let mut l = Lobby::new("ABC123".to_string(), 4);
        let a = Uuid::new_v4();
        l.add_player(a, "Ana".into()).unwrap();
        let e = l.add_player(Uuid::new_v4(), "Ana".into()).unwrap_err();
        assert_eq!((e.code, e.args.as_ref().and_then(|a| a["nick"].as_str())), ("name_taken", Some("Ana")));
        assert!(e.text.contains("Ana"), "el texto en español sigue ahí de respaldo");

        let e = l.set_player_ready(&Uuid::new_v4(), true).unwrap_err();
        assert_eq!(e.code, "player_not_found");
        l.status = LobbyStatus::Playing;
        assert_eq!(l.set_player_ready(&a, true).unwrap_err().code, "game_started");
        assert_eq!(l.set_spectator(&a, true).unwrap_err().code, "no_spectate_in_game");
        l.status = LobbyStatus::Waiting;
        assert_eq!(l.start_kick(a, Uuid::new_v4()).unwrap_err().code, "kick_bad_target");
    }

    #[test]
    fn test_start_game() {
        let mut lobby = Lobby::new("TEST123".to_string(), 2);
        let player1_id = Uuid::new_v4();
        let player2_id = Uuid::new_v4();

        lobby.add_player(player1_id, "Player1".to_string()).unwrap();
        lobby.add_player(player2_id, "Player2".to_string()).unwrap();
        lobby.set_player_ready(&player1_id, true).unwrap();
        lobby.set_player_ready(&player2_id, true).unwrap();

        let result = lobby.start_game();
        assert!(result.is_ok());
        assert_eq!(lobby.status, LobbyStatus::Playing);
        assert!(lobby.game_state.is_some());

        let game_state = lobby.game_state.unwrap();
        assert_eq!(game_state.players.len(), 2);
        assert_eq!(game_state.center_cards.len(), 4);
    }

    // ── Chat y clasificación de la sala ───────────────────────────────────

    #[test]
    fn the_room_pool_follows_whether_a_bot_is_seated() {
        use crate::elo::Pool;
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        assert_eq!(lobby.pool(), Pool::Glory, "una sala vacía, y una de solo personas, es glory");
        lobby.add_player(Uuid::new_v4(), "Ana".to_string()).unwrap();
        lobby.add_player(Uuid::new_v4(), "Beto".to_string()).unwrap();
        assert_eq!(lobby.pool(), Pool::Glory);
        lobby.add_player(Uuid::new_v4(), "🤖 Bot 1".to_string()).unwrap();
        lobby.players.last_mut().unwrap().is_bot = true;
        assert_eq!(lobby.pool(), Pool::Fun, "con un bot, aunque jueguen dos personas, es fun");
        let bot = lobby.players.last().unwrap().id;
        lobby.remove_player(&bot);
        assert_eq!(lobby.pool(), Pool::Glory, "al echarlo vuelve a glory");
    }

    #[test]
    fn the_chat_keeps_only_the_latest_lines() {
        use super::super::messages::ChatLine;
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        for i in 0..(crate::chat::KEEP + 25) {
            lobby.push_chat(ChatLine { from: "Ana".into(), text: format!("mensaje {i}"), at: i as u64 });
        }
        assert_eq!(lobby.chat.len(), crate::chat::KEEP);
        assert_eq!(lobby.chat.front().unwrap().text, "mensaje 25", "se tiran las más viejas");
        assert_eq!(lobby.chat.back().unwrap().text, format!("mensaje {}", crate::chat::KEEP + 24));
    }

    #[test]
    fn the_chat_survives_everyone_leaving_while_the_room_stays_open() {
        use super::super::messages::ChatLine;
        let mut lobby = Lobby::new("TEST123".to_string(), 4);
        let ana = Uuid::new_v4();
        lobby.add_player(ana, "Ana".to_string()).unwrap();
        lobby.push_chat(ChatLine { from: "Ana".into(), text: "hola".into(), at: 1 });
        lobby.remove_player(&ana);   // se cae: la sala se guarda un rato para que vuelva
        assert!(lobby.empty_since.is_some());
        assert_eq!(lobby.chat.len(), 1, "el historial dura lo que dure la sala");
    }

    // ── Transacciones: dos mensajes a la vez no se pisan ──────────────────

    /// El fallo de la partida del 2026-10-02: dos personas soltaron una carta en
    /// el mismo milisegundo y una de las dos jugadas se perdió (cada una leía una
    /// copia de la sala y la última en escribir borraba lo de la otra). Un bot se
    /// quedó 6 minutos pidiendo cartas que el servidor ya no le debía.
    /// Aquí, 200 tareas a la vez, cada una sienta a alguien: si una se pisa, faltan.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_transactions_do_not_overwrite_each_other() {
        let manager = Arc::new(LobbyManager::new());
        let id = manager.create_lobby(8, true).await;
        // `Lobby::new` limita a 8: aquí hacen falta muchos más sentados.
        manager.mutate(&id, |l| l.max_players = 255).await.unwrap();
        let mut tareas = Vec::new();
        for i in 0..200 {
            let (m, id) = (manager.clone(), id.clone());
            tareas.push(tokio::spawn(async move {
                let mut txn = m.txn(&id).await.unwrap();
                // Un cambio de tarea justo en mitad: ahí se colaban las otras.
                tokio::task::yield_now().await;
                txn.add_player(Uuid::new_v4(), format!("p{i}")).unwrap();
                txn.commit().await;
            }));
        }
        for t in tareas { t.await.unwrap(); }
        assert_eq!(manager.get_lobby(&id).await.unwrap().players.len(), 200);
    }

    /// `mutate` y `txn` comparten candado: un `mutate` a mitad de una transacción
    /// abierta no queda borrado cuando ésta escribe.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mutate_and_transactions_do_not_overwrite_each_other() {
        let manager = Arc::new(LobbyManager::new());
        let id = manager.create_lobby(8, true).await;
        // `Lobby::new` limita a 8: aquí hacen falta muchos más sentados.
        manager.mutate(&id, |l| l.max_players = 255).await.unwrap();
        let mut tareas = Vec::new();
        for i in 0..100 {
            let (m1, id1) = (manager.clone(), id.clone());
            tareas.push(tokio::spawn(async move {
                let mut txn = m1.txn(&id1).await.unwrap();
                tokio::task::yield_now().await;
                txn.add_player(Uuid::new_v4(), format!("t{i}")).unwrap();
                txn.commit().await;
            }));
            let (m2, id2) = (manager.clone(), id.clone());
            tareas.push(tokio::spawn(async move {
                m2.mutate(&id2, |l| { l.add_player(Uuid::new_v4(), format!("m{i}")).unwrap(); }).await.unwrap();
            }));
        }
        for t in tareas { t.await.unwrap(); }
        assert_eq!(manager.get_lobby(&id).await.unwrap().players.len(), 200);
    }

    /// Un `return` a medias (la transacción se descarta sin `commit`) no escribe
    /// nada y no deja la sala bloqueada.
    #[tokio::test]
    async fn a_dropped_transaction_writes_nothing_and_frees_the_room() {
        let manager = LobbyManager::new();
        let id = manager.create_lobby(4, true).await;
        {
            let mut txn = manager.txn(&id).await.unwrap();
            txn.add_player(Uuid::new_v4(), "Ana".to_string()).unwrap();
        }
        assert!(manager.get_lobby(&id).await.unwrap().players.is_empty());
        let otra = tokio::time::timeout(Duration::from_millis(500), manager.txn(&id)).await;
        assert!(otra.is_ok(), "la sala quedó bloqueada tras descartar la transacción");
    }

    /// Una sala cerrada mientras alguien tenía la transacción no resucita al escribir.
    #[tokio::test]
    async fn committing_to_a_closed_room_does_not_bring_it_back() {
        let manager = LobbyManager::new();
        let id = manager.create_lobby(4, true).await;
        let mut txn = manager.txn(&id).await.unwrap();
        txn.add_player(Uuid::new_v4(), "Ana".to_string()).unwrap();
        manager.remove_lobby(&id).await;
        txn.commit().await;
        assert!(manager.get_lobby(&id).await.is_none());
    }

    /// Transacciones de salas distintas no se esperan entre sí.
    #[tokio::test]
    async fn transactions_of_different_rooms_do_not_block_each_other() {
        let manager = LobbyManager::new();
        let a = manager.create_lobby(4, true).await;
        let b = manager.create_lobby(4, true).await;
        let _ta = manager.txn(&a).await.unwrap();
        let tb = tokio::time::timeout(Duration::from_millis(500), manager.txn(&b)).await;
        assert!(tb.is_ok(), "la sala B esperó a la A");
    }
}
