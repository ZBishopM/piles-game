// ─── Jugadas ──────────────────────────────────────────────────────────────
// Los toques y arrastres de las cartas los recoge partida/partida.ts (en las filas, que no se
// redibujan nunca: un onclick por carta se perdía si el centro se redibujaba con el dedo
// encima). Aquí, lo que pasa al jugar: soltar, coger, cambiar y revelar sets.
import { emitir } from './bus.js';
import { est, opponentFlippedSets, qteBlockedCards, porId, type Msg, type Set6 } from './estado.js';
import type { CardInfo } from '../tipos/CardInfo';
import { diag, send, srvText } from './red.js';
import { updateSetNav, renderCenterCards, renderYourCards, renderPlayersProgress, buildCard, cardRectAt, flyCard, clearDebtCountdown } from './tablero.js';
import { playSfx } from './sonido.js';
import { playTaunt } from './burlas.js';
import { stunnedUntil, isStunned } from './pelea.js';

export function clearPending() {
    document.querySelectorAll('.card-pending')
        .forEach(el => el.classList.remove('card-pending'));
}

/** La jugada no toca ahora. El toque SÍ se registró, y decirlo evita que se
 *  insista pensando que no ha entrado. */
function refuseTap(el: HTMLElement | null | undefined) {
    if (!el) return;
    playSfx('refused');
    el.classList.remove('refused');
    void el.offsetWidth;          // reinicia la animación si se repite el toque
    el.classList.add('refused');
    setTimeout(() => el.classList.remove('refused'), 300);
}

// ─── Intercambio de cartas ────────────────────────────────────────────────
// No hay intercambio 1↔1: tocar una carta tuya la suelta al centro, y tocar
// una del centro la coge. Nada que seleccionar, nada que confirmar.
/** Una jugada pedida cuenta como "en vuelo" este rato. Pasado esto se da por
 *  perdida y se deja volver a tocar: es el seguro por si el servidor no
 *  contesta (el mayor RTT visto fue 1,9 s). */
const PENDING_MAX_MS = 2500;
const enVuelo = (p: { t: number } | null) => !!p && Date.now() - p.t < PENDING_MAX_MS;

export function onPlayerCardClick(index: number, el?: HTMLElement | null) {
    // Solo te frena TU pelea. Que peleen otros dos no es motivo para dejarte
    // quieto: sigues jugando con tus cartas y con el resto del centro.
    // Debiendo una carta no se puede soltar otra: primero se tapa el hueco.
    if (est.qteActive || isStunned() || owesCard()) return refuseTap(el);
    // Ya soltaste una y el servidor aún no ha contestado: otro toque no añade
    // nada. Antes cada toque mandaba otro `drop_card`, el servidor rechazaba
    // los sobrantes ("Coge una carta del centro antes de soltar otra") y su
    // `swap_failed` borraba el estado pendiente de lo que SÍ estabas haciendo
    // (visto 4 veces en dos partidas, con 3 duplicados en el mismo milisegundo).
    if (enVuelo(est.pendingDrop)) return;
    const set = est.currentSetIndex, card = (est.allSets[set] || [])[index];
    if (!card) return;
    // El vuelo sale de donde está la carta ahora (si la arrastraste, de donde la soltaste).
    const desde = cardRectAt('yourCards', index);
    est.pendingDrop = { index, set, card, t: Date.now() };
    playSfx('drop', card.id);
    send({ type: 'drop_card', my_card_index: index });
    // Por adelantado: sin esperar al servidor, la carta deja tu set y cae al centro.
    // swap_success lo confirma sin repetir nada; swap_failed la devuelve (deshacerSoltar).
    est.allSets[set][index] = null;
    if (!est.centerCards.some(c => c.id === card.id)) est.centerCards = [...est.centerCards, card];
    renderYourCards();
    renderCenterCards();
    const hueco = est.centerSlots.indexOf(card.id);
    if (hueco !== -1) flyCard(card, desde, 'centerCards', hueco);
}

/** La soltada por adelantado no se hizo: vuelve a su sitio de tu set y sale del centro. */
function deshacerSoltar() {
    const d = est.pendingDrop;
    if (!d) return;
    if (est.allSets[d.set] && !est.allSets[d.set][d.index]) est.allSets[d.set][d.index] = d.card;
    est.centerCards = est.centerCards.filter(c => c.id !== d.card.id);
    renderYourCards();
    renderCenterCards();
}

export function onCenterCardClick(cardId: number, el?: HTMLElement | null) {
    // Sin mensaje: la etiqueta PELEADA sobre la carta ya explica por qué no
    // pasa nada. La carta en disputa es la única intocable; las demás siguen
    // disponibles para quien no está peleando.
    //
    // Pero si DEBES una carta y se rechaza el toque, queda anotado con el
    // motivo: es justo el caso de "no me deja seleccionar", y hasta ahora no
    // dejaba rastro.
    const rechazo = (why: string) => {
        if (owesCard()) {
            diag.note('tap_refused', {
                why, qte: est.qteActive, stun_ms: Math.max(0, stunnedUntil - Date.now()),
                blocked: qteBlockedCards.size, p_take_ms: est.pendingTake ? Date.now() - est.pendingTake.t : null,
            });
        }
        return refuseTap(el);
    };
    if (est.qteActive) return rechazo('qte');
    if (isStunned()) return rechazo('stun');
    if (qteBlockedCards.has(cardId)) return rechazo('blocked');
    // Solo se coge para tapar un hueco: sin deuda no hay dónde meterla. Es el
    // "no pasa nada" más frecuente, así que conviene que se vea.
    if (!owesCard()) return refuseTap(el);
    // Ya pediste una (la misma o OTRA) y el servidor aún no ha contestado: el
    // segundo toque no añade nada. Antes solo se miraba la misma carta; pedir
    // otra mandaba otro `take_card`, el servidor lo rechazaba y su
    // `swap_failed` borraba la carta fantasma de la primera.
    if (enVuelo(est.pendingTake)) return;
    const card = est.centerCards.find(c => c.id === cardId);
    const set = est.currentSetIndex, slot = (est.allSets[set] || []).findIndex(c => !c);
    if (!card || slot === -1) return;
    const centerIndex = est.centerSlots.indexOf(cardId);
    const desde = cardRectAt('centerCards', centerIndex);
    est.pendingTake = { centerIndex, card, t: Date.now(), set, slot };
    // Por id: el centro se reordena en cuanto alguien coge o suelta, así que
    // una posición deja de referirse a la misma carta.
    send({ type: 'take_card', card_id: card.id });
    // Por adelantado, como al soltar: la carta deja el centro y vuela a tu hueco ya.
    // swap_success lo confirma sin repetir nada; si otro la tenía, o hay pelea, la
    // mano del rival te la arranca (deshacerCoger, pelea.ts).
    est.allSets[set][slot] = card;
    est.centerCards = est.centerCards.filter(c => c.id !== card.id);
    renderYourCards();
    renderCenterCards();
    flyCard(card, desde, 'yourCards', slot);
}

/** La cogida por adelantado no se hizo: sale de tu mano. Si otro se la llevó (`gone`), un
 *  guante te la arranca de la mano (desde la franja de `by`, si el servidor lo dice; solo
 *  lo dice si tiene burla); si no (regla), vuelve al centro. */
function deshacerCoger(gone: boolean, by?: string | null) {
    const t = est.pendingTake;
    if (!t) return;
    const set = est.allSets[t.set];
    if (set?.[t.slot]?.id === t.card.id) {
        const desde = t.set === est.currentSetIndex ? cardRectAt('yourCards', t.slot) : null;
        set[t.slot] = null;
        if (desde && gone) emitir('robo', desde, t.card, by ?? null);
    }
    if (!gone && !est.centerCards.some(c => c.id === t.card.id)) est.centerCards = [...est.centerCards, t.card];
    renderYourCards();
    renderCenterCards();
}

/** Movimiento confirmado. La carta vuela de donde salió a donde ha llegado:
 *  al centro si la soltaste, a tu hueco si la cogiste o ganaste la pelea. */
export function onSwapSuccess(msg: Msg<'swap_success'>) {
    const drop = est.pendingDrop;
    const take = est.pendingTake;
    const won = est.qteWonSlot;
    const wonFight = !drop && !take && won !== null;

    // Medir el punto de partida antes de que el redibujado borre los nodos.
    const fromCenter = won && wonFight && won.index !== null ? cardRectAt('centerCards', won.index) : null;

    const oldSet = (est.allSets[msg.set_index] || []).slice();

    if (msg.your_new_set) est.allSets[msg.set_index] = msg.your_new_set;
    est.centerCards = msg.center_cards;
    renderYourCards();
    renderCenterCards();
    updateSetNav();

    if (won && wonFight) {
        // Pelea ganada: la carta sale del centro y aterriza en tu set. Ese
        // vuelo es todo el "has ganado" que hace falta.
        const slot = findChangedSlot(oldSet, msg.your_new_set);
        if (slot !== -1) {
            flyCard(won.card, fromCenter, 'yourCards', slot, true);
        }
        est.qteWonSlot = null;
    }
    // (Soltadas y cogidas ya volaron al tocarlas: onPlayerCardClick, onCenterCardClick.)
    est.pendingDrop = null;
    est.pendingTake = null;
    if (est.volteoEnEspera !== null) { const i = est.volteoEnEspera; est.volteoEnEspera = null; flipCurrentSet(i); }
    clearPending();
    updateOwingUi();
}

/** La jugada no salió. Se deshace lo que se había pintado por adelantado.
 *
 *  Llegar tarde a una carta es lo más normal del mundo con cuatro jugadores, y
 *  no es culpa de nadie: un cartelito de "esa carta ya no está" cada vez que
 *  alguien se te adelanta es ruido y encima se lee como un error tuyo. Se
 *  deshace el movimiento y se sigue.
 *
 *  Solo se dice algo cuando el jugador puede hacer algo al respecto —debes una
 *  carta, estás verificando—, y eso lo marca el servidor con `kind`, no el
 *  texto: decidir comparando el texto ya rompió esto una vez. */
/** `msg` puede ser solo `{ kind: 'gone' }`: lo sintetiza `stunned` (red.ts). */
export function onSwapFailed(msg: Partial<Msg<'swap_failed'>>) {
    deshacerSoltar();
    deshacerCoger((msg.kind || 'rule') === 'gone' && !!msg.code, msg.by);
    est.pendingDrop = null;
    est.pendingTake = null;
    est.volteoEnEspera = null;   // sin la carta vuelves a deber: no se puede revelar
    clearPending();
    emitir('onSwapFailed', msg);   // aquí y no al final: lo de abajo sale antes en casi todos los casos

    if (est.qtePlayers.includes(est.currentNickname) || isStunned()) return;

    // Los mensajes viejos no traen `kind`; se tratan como antes.
    const kind = msg.kind || 'rule';
    if (kind === 'gone') {
        renderYourCards();
        renderCenterCards();
        // Burla del que se la llevó (solo si estás jugando; en pelea o aturdido ya
        // se salió arriba).
        // Sin texto: suena su burla y destella su franja del marcador (partida/partida.ts).
        if (msg.taunt && !est.soyEspectador) playTaunt(msg.taunt);
        return;
    }
    if (!msg.reason) return;
    renderYourCards();
    renderCenterCards();
    avisar(`⚠️ ${srvText(msg, 'swapfail')}`);
}

/** Primer hueco cuya carta cambió, comparando por id. El servidor manda los
 *  arrays enteros y nunca dice qué se movió, así que hay que deducirlo. */
function findChangedSlot(oldCards: Set6, newCards: Set6 | null | undefined) {
    if (!newCards) return -1;
    for (let i = 0; i < newCards.length; i++) {
        if (!oldCards[i] || oldCards[i]?.id !== newCards[i]?.id) return i;
    }
    return -1;
}

// ─── Soltar y coger ───────────────────────────────────────────────────────
// Soltar deja un hueco en tu set y añade la carta al centro, donde cualquiera
// puede cogerla. Hasta taparlo no se puede soltar otra, ni intercambiar, ni
// mostrar sets — el servidor lo comprueba igualmente. Lo que espera respuesta:
// `est.pendingDrop` y `est.pendingTake`.

/** ¿Hay algún hueco sin tapar en alguno de mis sets? */
export function owesCard() {
    return est.allSets.some(set => (set || []).some(card => !card));
}

/** Refleja en el tablero si debes una carta: tus cartas se apagan y el centro
 *  se resalta como lo único con lo que puedes actuar. */
export function updateOwingUi() {
    const owing = owesCard();
    document.getElementById('gameScreen')?.classList.toggle('owing', owing);
    // Los botones de set se apagan mientras debes, para que se vea que no es
    // que no respondan: es que ahora solo se puede coger del centro.
    document.querySelectorAll<HTMLButtonElement>('.set-btn').forEach(b => { b.disabled = owing; });
    // Deuda saldada: fuera la cuenta atrás, la hayas tapado tú o te la hayan
    // tapado. Se hace aquí porque es el único sitio por el que pasan todos los
    // caminos que cambian el estado de deuda.
    if (!owing) clearDebtCountdown();
}

/** Un aviso corto sobre tu mano (partida/pistas.ts lo pinta, como texto: puede llevar apodos). */
export function avisar(texto: string, ms = 2500) {
    emitir('aviso', texto, ms);
}

// ─── Cambio de set ────────────────────────────────────────────────────────
export function switchSet(index: number) {
    if (index === est.currentSetIndex) return;
    // Debiendo una carta no se cambia de set: el hueco se quedaría en un set
    // que no estás viendo. El servidor también lo rechaza.
    if (owesCard()) return;
    const antes = est.currentSetIndex;
    est.currentSetIndex = index;
    send({ type: 'switch_set', set_index: index });
    // Una carta que aún vuela hacia tu mano iba al hueco del set de antes:
    // seguía volando encima del nuevo y rebotaba sobre una carta ajena.
    document.querySelectorAll<HTMLElement & { finishFlight?: (land?: boolean) => void }>('#fxLayer .card[data-row="yourCards"]').forEach(c => c.finishFlight?.(false));
    renderYourCards();
    emitir('switchSet', index, antes);
}

// ─── Voltear sets ─────────────────────────────────────────────────────────
// `i`: el set fijado al empezar el gesto. El revelado espera 1 s; si en ese rato
// cambiabas de set, se volteaba el nuevo en vez del que pediste.
/** Revelar (u ocultar) un set. Con una cogida en vuelo se espera a que se confirme: el
 *  servidor retiene la cogida (CONFLICT_WINDOW, 300 ms) y mientras tanto sigues debiendo
 *  carta, así que un flip_set que llegara entonces lo ignoraba en silencio. Era el «no
 *  voltea si lo hago rápido»: coger y revelar seguido. */
export function flipCurrentSet(i = est.currentSetIndex) {
    if (est.pendingTake) { est.volteoEnEspera = i; return; }
    send({ type: 'flip_set', set_index: i });
}

/** Revelar (u ocultar) el set que ves: la tecla ↓ y el botón opcional (#revelarBtn). */
export function revelarSet() {
    if (est.soyEspectador || est.qteActive) return;
    if (!owesCard() || est.pendingTake) flipCurrentSet();   // debiendo, el servidor lo ignora (la pista ya dice que cojas)
}

// Con teclado se revela (u oculta) el set que ves con ↓, la misma dirección que el gesto.
document.addEventListener('keydown', e => {
    if (e.key !== 'ArrowDown' || e.repeat || est.soyEspectador || est.qteActive) return;
    if (!document.getElementById('gameScreen')?.classList.contains('active')) return;
    const t = e.target as HTMLElement | null;
    if (t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.isContentEditable)) return;
    e.preventDefault();
    revelarSet();
});

// Botón para revelar, junto a tus sets: lo normal, porque a mucha gente le cuesta deslizar.
// La opción «Solo swipe» (Perfil, la sala o el ojo de la partida) lo quita y deja solo el gesto ↓;
// se guarda en el navegador. body.con-revelar enseña el botón (partida.css).
const CLAVE_SOLO_SWIPE = 'piles.soloSwipe';
export function conBotonRevelar() {
    try { return localStorage.getItem(CLAVE_SOLO_SWIPE) !== '1'; } catch { return true; }
}
export function ponerBotonRevelar(si: boolean) {
    try { localStorage.setItem(CLAVE_SOLO_SWIPE, si ? '0' : '1'); } catch { /* modo privado */ }
    document.body.classList.toggle('con-revelar', si);
    emitir('botonRevelar', si);
}
export const alternarBotonRevelar = () => ponerBotonRevelar(!conBotonRevelar());
document.body.classList.toggle('con-revelar', conBotonRevelar());

export function onSetFlipped(playerName: string, setIndex: number, cards: CardInfo[]) {
    const isFlipped = cards.length > 0;

    if (playerName === est.currentNickname) {
        est.myFlippedSets[setIndex] = isFlipped;
        if (setIndex === est.currentSetIndex) document.getElementById('yourCards')?.classList.toggle('volteado', isFlipped);
        updateSetNav();
    } else {
        if (!opponentFlippedSets.has(playerName)) {
            opponentFlippedSets.set(playerName, new Map());
        }
        const playerMap = opponentFlippedSets.get(playerName)!;
        if (isFlipped) {
            playerMap.set(setIndex, cards[0]);
        } else {
            playerMap.delete(setIndex);
        }
        // Los sets revelados viven en el marcador de arriba: repintarlo es todo
        // lo que hay que hacer cuando alguien enseña uno.
        renderPlayersProgress();
    }
}

// ─── QTE ─────────────────────────────────────────────────────────────────
// Avisos de pelea para quien mira, por carta en disputa.
//
// Era una sola variable, y con dos peleas a la vez la segunda pisaba a la
// primera: el aviso de la primera se quedaba colgado en pantalla para siempre,
// porque ya no quedaba nada que lo apuntara para poder borrarlo.
export const qteNotifs = new Map<number, HTMLElement>();

/** Cuánto dura el resultado en pantalla antes de volver al tablero. */
export const FIGHT_RESULT_MS = 800;

