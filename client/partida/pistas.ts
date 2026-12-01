// Pistas: una línea sobre tu mano y un dedo fantasma que dibuja el gesto que toca.
// Solo enseñan: pointer-events:none, así que los gestos de partida.ts no cambian.
// NUNCA miran si un set está completo: equivocarse al revelar es parte del juego (para eso
// está la verificación). Salen por jugadas y tiempo, no por el contenido de tus cartas.
//   · Debes carta → «Coge una carta del centro» y el dedo toca el centro.
//   · Primeras partidas, hasta tu primera jugada → cómo se suelta una carta.
//   · Primeras partidas, tras tu primera jugada → «↓ revelar · ← → cambiar de set», unos segundos.
//   · Verificación fallida → qué hacer con los sets que se volvieron a tapar.
import { al } from '../juego/bus.js';
import { est } from '../juego/estado.js';
import type { ServerMessage } from '../tipos/ServerMessage';
import { owesCard } from '../juego/toques.js';

type Gesto = 'toque' | 'abajo' | null;
type Pista = { clave: string; texto: string; gesto: Gesto; sobre: 'mano' | 'centro' };

const PARTIDAS_CON_PISTAS = 3;   // partidas (en las que jugaste algo) que aún enseñan
const DURA_REVELAR = 6000;       // ms que se ve la pista de revelar

const leerN = () => { try { return Number(localStorage.getItem('piles.pistas')) || 0; } catch { return 0; } };
const guardarN = (n: number) => { try { localStorage.setItem('piles.pistas', String(n)); } catch { /* sin almacenamiento */ } };

(() => {
    let el: HTMLElement | null = null;
    let actual: string | null = null;
    let novato = false;          // esta partida aún enseña
    let jugo = false;            // ya hiciste alguna jugada en esta partida
    let revelarHasta = 0;        // hasta cuándo se ve la pista de revelar
    let terminada = false;
    let fallo = 0;               // hasta cuándo se ve el aviso de verificación fallida
    let reloj: ReturnType<typeof setTimeout> | undefined;

    function crear() {
        if (el) return el;
        el = document.createElement('div');
        el.id = 'pista';
        el.setAttribute('aria-live', 'polite');
        el.innerHTML = '<span class="pista-texto"></span><i class="pista-dedo" aria-hidden="true"></i>';
        return el;
    }

    function poner(p: Pista | null) {
        const pantalla = document.getElementById('gameScreen');
        if (!p || !pantalla) {
            if (el && actual) { el.classList.remove('ve'); actual = null; }
            return;
        }
        const e = crear();
        if (e.parentElement !== pantalla) pantalla.append(e);
        const destino = document.getElementById(p.sobre === 'centro' ? 'centerCards' : 'yourCards');
        const r = destino?.getBoundingClientRect(), base = pantalla.getBoundingClientRect();
        if (r) {
            e.style.setProperty('--x', `${r.left - base.left + r.width / 2}px`);
            e.style.setProperty('--y', `${r.top - base.top}px`);
            e.style.setProperty('--h', `${r.height}px`);
        }
        if (actual === p.clave) return;
        actual = p.clave;
        e.querySelector('.pista-texto')!.textContent = p.texto;
        e.dataset.gesto = p.gesto ?? '';
        e.dataset.sobre = p.sobre;
        e.classList.remove('ve'); void e.offsetWidth; e.classList.add('ve');
    }

    function elegir(): Pista | null {
        const pantalla = document.getElementById('gameScreen');
        if (!pantalla?.classList.contains('active') || est.soyEspectador || terminada || !est.allSets.length) return null;
        if (document.getElementById('yourCards')?.classList.contains('en-tabla')) { revelarHasta = 0; return null; }   // ya lo hace
        if (owesCard()) return { clave: 'debe', texto: t('swap.owing'), gesto: 'toque', sobre: 'centro' };
        if (Date.now() < fallo) return { clave: 'fallo', texto: t('pista.fallo'), gesto: null, sobre: 'mano' };
        if (Date.now() < revelarHasta) return { clave: 'revelar', texto: t('gest.sethint'), gesto: 'abajo', sobre: 'mano' };
        if (novato && !jugo) return { clave: 'inicio', texto: t('pista.inicio'), gesto: 'toque', sobre: 'mano' };
        return null;
    }

    function programar(ms: number) {
        clearTimeout(reloj);
        reloj = setTimeout(revisar, ms + 20);
    }
    function revisar() { poner(elegir()); }

    // Cualquier cambio de tu mano, del centro o de set vuelve a mirar
    for (const ev of ['updateSetNav', 'renderCenterCards', 'switchSet']) al(ev, () => requestAnimationFrame(revisar));

    al('onGameStart', () => {
        // Una reconexión también trae game_start: la partida solo cuenta al salir de ella (abajo).
        novato = leerN() < PARTIDAS_CON_PISTAS;
        jugo = false; revelarHasta = 0; terminada = false; fallo = 0;
        poner(null);
        setTimeout(revisar, 900);   // tras el reparto
    });
    // Tu primera jugada: ya sabes soltar; ahora, cómo se revela
    al('antesDeMensaje', (msg: ServerMessage) => {
        if (msg?.type !== 'game_update' || msg.moved?.by !== est.currentNickname || jugo) return;
        jugo = true;
        if (novato) { revelarHasta = Date.now() + DURA_REVELAR; programar(DURA_REVELAR); }
        requestAnimationFrame(revisar);
    });
    al('onVerificationFailed', (nick: string) => {
        if (nick !== est.currentNickname) return;
        fallo = Date.now() + 5000;
        revisar();
        programar(5000);
    });
    al('onVerificationSuccess', (nick: string) => { if (nick === est.currentNickname) { terminada = true; poner(null); } });
    al('showScreen', (id: string) => {
        if (id === 'gameScreen') return;
        if (jugo) { guardarN(leerN() + 1); jugo = false; }   // una partida jugada de verdad
        poner(null);
    });
    addEventListener('resize', () => { if (actual) revisar(); });   // poner() vuelve a medir
})();
