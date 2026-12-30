// Pistas: una línea sobre tu mano y un guante (el de las peleas, manos.ts) que hace el gesto.
// Solo enseñan: pointer-events:none, así que los gestos de partida.ts no cambian.
// NUNCA miran si un set está completo: equivocarse al revelar es parte del juego (para eso
// está la verificación). Salen por jugadas y tiempo, no por el contenido de tus cartas.
//   · Primeras partidas, hasta tu primera jugada → el guante toca una carta tuya: así se suelta.
//   · Debes carta → el guante toca una carta del centro: así se coge.
//   · Primeras partidas, tras tu primera jugada → «↓ revelar · ← → cambiar de set», unos segundos.
//   · Primeras partidas, al revelar tu primer set → cómo se vuelve a tapar si te equivocaste.
//     (Estas dos enseñan el gesto: solo con «Solo swipe»; con el botón de revelar no salen.)
//   · Verificación fallida → qué hacer con los sets que se volvieron a tapar.
//   · avisar() (juego/toques.ts) → un aviso de unos segundos: por qué falló un intercambio, etc.
import { al } from '../juego/bus.js';
import { est } from '../juego/estado.js';
import type { ServerMessage } from '../tipos/ServerMessage';
import { owesCard, conBotonRevelar } from '../juego/toques.js';

type Gesto = 'toque' | 'abajo' | null;
type Pista = { clave: string; texto: string; gesto: Gesto; sobre: 'mano' | 'centro' };

const PARTIDAS_CON_PISTAS = 3;   // partidas (en las que jugaste algo) que aún enseñan
const DURA_REVELAR = 6000;       // ms que se ve la pista de revelar
const DURA_TAPAR = 5000;         // ms que se ve cómo volver a tapar un set

const leerN = () => { try { return Number(localStorage.getItem('piles.pistas')) || 0; } catch { return 0; } };
const guardarN = (n: number) => { try { localStorage.setItem('piles.pistas', String(n)); } catch { /* sin almacenamiento */ } };

(() => {
    let el: HTMLElement | null = null;
    let actual: string | null = null;
    let novato = false;          // esta partida aún enseña
    let jugo = false;            // ya hiciste alguna jugada en esta partida
    let revelarPendiente = false; // toca enseñar cómo se revela en cuanto se pueda ver
    let revelarHasta = 0;        // hasta cuándo se ve la pista de revelar
    let revelados = 0;           // sets tuyos boca arriba (para ver cuándo revelas uno)
    let taparVisto = false;      // ya se enseñó cómo volver a tapar
    let taparHasta = 0;
    let terminada = false;
    let fallo = 0;               // hasta cuándo se ve el aviso de verificación fallida
    let aviso: { texto: string; hasta: number } | null = null;   // toques.avisar(): fallo de intercambio, carta forzada…
    let reloj: ReturnType<typeof setTimeout> | undefined;

    function crear() {
        if (el) return el;
        el = document.createElement('div');
        el.id = 'pista';
        el.setAttribute('aria-live', 'polite');
        el.innerHTML = '<span class="pista-texto"><b></b></span><i class="pista-mano" aria-hidden="true"></i>';
        return el;
    }

    /** Dónde apunta el dedo del guante: una carta de verdad (la primera de la fila), no el
     *  centro de la fila, que en el centro de la mesa suele ser un hueco. */
    function blanco(p: Pista): DOMRect | null {
        const fila = document.getElementById(p.sobre === 'centro' ? 'centerCards' : 'yourCards');
        if (!fila) return null;
        if (p.gesto !== 'toque') return fila.getBoundingClientRect();
        const carta = fila.querySelector<HTMLElement>('.card[data-tap]:not(.card-empty)');
        return (carta ?? fila).getBoundingClientRect();
    }

    function poner(p: Pista | null) {
        const pantalla = document.getElementById('gameScreen');
        if (!p || !pantalla) {
            if (el && actual) { el.classList.remove('ve'); actual = null; }
            return;
        }
        const e = crear();
        if (e.parentElement !== pantalla) pantalla.append(e);
        // La franja siempre sobre tu mano (arriba del centro chocaba con los avisos de peleas
        // ajenas); el guante, donde toque.
        const r = document.getElementById('yourCards')?.getBoundingClientRect(), b = blanco(p), base = pantalla.getBoundingClientRect();
        if (r) {
            const x = r.left - base.left + r.width / 2, y = r.top - base.top;
            e.style.setProperty('--x', `${x}px`);
            e.style.setProperty('--y', `${y}px`);
            e.style.setProperty('--h', `${r.height}px`);
            // La yema del guante, relativa a la línea: al centro de la carta, o arriba de la mano
            if (b) {
                e.style.setProperty('--mx', `${b.left - base.left + b.width / 2 - x}px`);
                e.style.setProperty('--my', `${p.gesto === 'toque' ? b.top - base.top + b.height * 0.55 - y : 8}px`);
            }
        }
        if (actual === p.clave) return;
        actual = p.clave;
        e.querySelector('.pista-texto b')!.textContent = p.texto;
        e.dataset.gesto = p.gesto ?? '';
        e.dataset.sobre = p.sobre;
        e.classList.remove('ve'); void e.offsetWidth; e.classList.add('ve');
    }

    function elegir(): Pista | null {
        const pantalla = document.getElementById('gameScreen');
        if (!pantalla?.classList.contains('active') || est.soyEspectador || terminada || !est.allSets.length) return null;
        if (document.getElementById('yourCards')?.classList.contains('en-tabla')) { revelarHasta = 0; revelarPendiente = false; return null; }   // ya lo hace
        const ahora = Date.now();
        if (aviso && ahora < aviso.hasta) return { clave: `aviso:${aviso.texto}`, texto: aviso.texto, gesto: null, sobre: 'mano' };
        // Debiendo, la de revelar no corre: si una cogida se deshizo (pelea), vuelve a empezar luego
        if (owesCard() && ahora < revelarHasta) { revelarHasta = 0; revelarPendiente = true; }
        if (owesCard()) return { clave: 'debe', texto: t(novato ? 'pista.coger' : 'swap.owing'), gesto: 'toque', sobre: 'centro' };
        if (ahora < fallo) return { clave: 'fallo', texto: t('pista.fallo'), gesto: null, sobre: 'mano' };
        // Con el botón para revelar a la vista no se enseña el gesto: solo con «Solo swipe»
        if (conBotonRevelar()) { taparHasta = revelarHasta = 0; revelarPendiente = false; }
        if (ahora < taparHasta) return { clave: 'tapar', texto: t('pista.tapar'), gesto: 'abajo', sobre: 'mano' };
        // La pista de revelar cuenta sus segundos desde que se puede ver (no mientras debes carta)
        if (revelarPendiente) { revelarPendiente = false; revelarHasta = ahora + DURA_REVELAR; programar(DURA_REVELAR); }
        if (ahora < revelarHasta) return { clave: 'revelar', texto: t('gest.sethint'), gesto: 'abajo', sobre: 'mano' };
        if (novato && !jugo) return { clave: 'inicio', texto: t('pista.inicio'), gesto: 'toque', sobre: 'mano' };
        return null;
    }

    // Un solo reloj, para lo primero que caduque (aviso, fallo, tapar o revelar); al saltar se vuelve a mirar.
    let proximo = Infinity;
    function programar(ms: number) {
        const cuando = Date.now() + ms;
        if (cuando >= proximo) return;
        clearTimeout(reloj);
        proximo = cuando;
        reloj = setTimeout(() => { proximo = Infinity; revisar(); }, ms + 20);
    }
    function revisar() {
        poner(elegir());
        // Lo que aún queda por caducar vuelve a programarse
        for (const h of [aviso?.hasta ?? 0, fallo, taparHasta, revelarHasta]) if (h > Date.now()) programar(h - Date.now());
    }

    // Cualquier cambio de tu mano, del centro o de set vuelve a mirar
    for (const ev of ['renderCenterCards', 'switchSet']) al(ev, () => requestAnimationFrame(revisar));
    al('updateSetNav', () => {
        // Acabas de revelar uno (el primero de la partida): cómo se tapa si te equivocaste
        const n = est.myFlippedSets.filter(Boolean).length;
        if (n > revelados && novato && !taparVisto) { taparVisto = true; revelarHasta = 0; taparHasta = Date.now() + DURA_TAPAR; }
        if (n < revelados) taparHasta = 0;   // ya lo tapaste: aprendido
        revelados = n;
        requestAnimationFrame(revisar);
    });

    al('onGameStart', () => {
        // Una reconexión también trae game_start: la partida solo cuenta al salir de ella (abajo).
        novato = leerN() < PARTIDAS_CON_PISTAS;
        jugo = false; revelarPendiente = false; revelarHasta = 0; terminada = false; fallo = 0; aviso = null;
        revelados = est.myFlippedSets.filter(Boolean).length; taparVisto = false; taparHasta = 0;
        poner(null);
        setTimeout(revisar, 900);   // tras el reparto
    });
    // Tu primera jugada: ya sabes soltar; ahora, cómo se revela
    al('antesDeMensaje', (msg: ServerMessage) => {
        if (msg?.type !== 'game_update' || msg.moved?.by !== est.currentNickname || jugo) return;
        jugo = true;
        revelarPendiente = novato;
        requestAnimationFrame(revisar);
    });
    al('aviso', (texto: string, ms: number) => {
        aviso = { texto, hasta: Date.now() + ms };
        revisar();
    });
    al('onVerificationFailed', (nick: string) => {
        if (nick !== est.currentNickname) return;
        fallo = Date.now() + 5000;
        revisar();
    });
    al('onVerificationSuccess', (nick: string) => { if (nick === est.currentNickname) { terminada = true; poner(null); } });
    al('showScreen', (id: string) => {
        if (id === 'gameScreen') return;
        if (jugo) { guardarN(leerN() + 1); jugo = false; }   // una partida jugada de verdad
        poner(null);
    });
    addEventListener('resize', () => { if (actual) revisar(); });   // poner() vuelve a medir
})();
