# Plan 14 — Modo mini al fijar, y onda animada en el tray

> **Estado: implementado.** En `gen-tray-icons.mjs`, `RECORDING_BARS` +
> `RECORDING_FRAMES` generan `recording-1..4` (SVG y PNG @1x/@2x/@3x); el
> fotograma 1 es byte a byte el `recording` estático. En `lib.rs`:
> `tray_anim_frame(state, tick)` (pura), `TRAY_ANIM_GENERATION`,
> `start_tray_animation` con `run_on_main_thread` y cadencia de 400 ms, todo
> colgando de `update_tray_state`, que sigue siendo el único dueño del icono.
> En el frontend, dos módulos puros nuevos — `src/window.ts` (`resizeSteps`,
> `WINDOW_MINI`) y `src/format.ts` (`formatTime`, movido desde `App.tsx`) — más
> la tira `mini-strip` en `App.tsx`/`App.css` y el hook `useWaveCols`. 3 tests
> Rust (201 en verde, `cargo test --lib`) y 6 tests de frontend
> (`npm test`). Pendiente verificación manual: §7.4-§7.7, que necesitan el
> binario compilado.
>
> Desviaciones respecto a lo planificado:
> - **Los tests de §7.1 y §7.2 no son de Rust.** Ambos cubren código de
>   frontend, y el repo no tenía runner de JS. En vez de duplicar la lógica en
>   Rust para poder testearla allí, se usa el runner integrado de Node
>   (`node --test`, con type stripping) sobre `tests/*.test.ts`: cero
>   dependencias nuevas, y el script `npm test`. Los ficheros viven fuera de
>   `src/` para que `tsc` no los mire y `npm run build` siga sin `@types/node`.
> - **La tira mide 344×40, no ~208×40.** El plan partía de marca + onda +
>   `MM:SS` + grabar/parar + desfijar; se le añadieron los botones de marcar y
>   capturar (§3.1 ampliado: la tira fijada es la única UI visible mientras
>   compartes pantalla, y son justo las dos acciones de ese momento). Medido en
>   Chrome con la tipografía real: 227 px de partes fijas y 21 columnas de onda,
>   sin desbordar. La onda es el único elemento elástico, así que el ancho
>   decide cuánta onda hay, no si algo cabe.
> - **El botón de captura de la tira hace pantalla completa**, no selección: la
>   cruceta la verían los demás. Selección sigue en el tray y en la ventana
>   normal.
> - **`markFlash` se parte en dos** (`markFlash` / `shotFlash`), para que el
>   destello caiga en el botón que hizo el trabajo. Antes una captura hacía
>   parpadear el botón de marcar.
> - **Fijar y desfijar cierran el drawer** en ambos sentidos, no solo al fijar:
>   `stopRec` abre el drawer de transcript, y estando fijado eso volvería a 700
>   px de alto al desfijar en lugar de a `WINDOW_CLOSED` (§3.1).

## 1. Objetivo

Dos señales de "sigo grabando" que no estorben:

1. **Al fijar (pin), la ventana se encoge** a una tira mínima con la marca de Rekk, la onda
   en vivo, el tiempo transcurrido, el botón de grabar/parar y uno para desfijar. Pensada
   para dejarla encima mientras compartes pantalla.
2. **El icono del tray anima su onda mientras se graba**, para que se note de reojo desde
   cualquier app.

## 2. Estado actual

- `isPinned` en `App.tsx` solo llama a `set_always_on_top`. La ventana mantiene su tamaño.
- Tamaños: `WINDOW_CLOSED` 472×240, `WINDOW_OPEN` 472×700, conmutados con `setSize`.
- **`tauri.conf.json` declara `minWidth: 360`, `minHeight: 200`** — bloquearía cualquier
  tamaño mini. El permiso `core:window:allow-set-min-size` **ya está concedido**, así que
  se puede bajar en tiempo de ejecución. `core:window:allow-start-dragging` también.
- La ventana ya es `decorations: false` y `transparent: true`.
- `renderWave` / `genCols` en `App.tsx` pintan la onda ASCII a partir de los niveles reales
  del evento `audio-meter`, con el ancho en columnas ya parametrizado (`waveCols`).
- Tray (plan 07 + iconos del 11): `update_tray_state` conmuta cuatro PNG monocromos
  generados por `scripts/gen-tray-icons.mjs`, que produce SVG y PNG desde una sola
  especificación.

## 3. Diseño

### 3.1 Modo mini

Fijar pasa a significar **siempre encima + tamaño mínimo**, que es como se ha pedido.

Contenido, en una sola fila: marca de Rekk, onda en vivo, `MM:SS`, grabar/parar, desfijar.
Punto de partida ~208×40; el implementador ajusta hasta que quepa sin apreturas a la
tipografía LCD actual.

- **El orden de las llamadas importa.** Para encoger: primero `setMinSize` al mínimo nuevo,
  después `setSize`. Para restaurar: primero `setSize`, después `setMinSize`. Al revés, la
  restricción vigente pisa el tamaño que se acaba de pedir.
- **Fijar cierra el drawer.** No tiene sentido una tira de 40 px con un panel abierto
  debajo, y al desfijar se vuelve a `WINDOW_CLOSED`, no al drawer que hubiera.
- **Arrastrable**: sin decoración no hay barra de título, así que la tira necesita su
  propia región de arrastre. Que no cubra los botones.
- **La onda es la de verdad**, no un adorno: reutiliza `genCols` con pocas columnas y los
  niveles que ya llegan por `audio-meter`. Parada, se queda plana.
- Sin grabar el modo mini sigue siendo válido: muestra `00:00` y el botón de grabar.

### 3.2 Animación del tray

Cuatro fotogramas de la onda en amplitudes crecientes y decrecientes, cíclicos, **generados
por `scripts/gen-tray-icons.mjs`** — la especificación de ese script es la única fuente de
verdad de esos iconos y no debe duplicarse a mano.

- **Cadencia lenta, ~400 ms por fotograma.** Un icono que parpadea rápido en la barra de
  menú es una molestia, y el objetivo es que se note de reojo, no que reclame atención.
- **Solo mientras se graba.** En pausa, el icono estático de pausa; parado, el de reposo.
  El hilo de animación arranca y muere con el estado, sin quedarse girando de fondo.
- **Cambiar el icono desde el hilo principal** (`run_on_main_thread`): tocar UI de AppKit
  desde otro hilo es fuente de fallos difíciles de reproducir.
- Que quede **una sola fuente de verdad del estado del tray**: `update_tray_state` ya
  decide qué icono toca; la animación es una capa encima, no un segundo sitio que también
  llame a `set_icon` y compita con él.

### 3.3 Relación con el aviso por inactividad

El plan 11 avisa activamente cuando llevas mucho en silencio. Esto es lo contrario: una
señal pasiva y continua de que sigues grabando. Se complementan y **no deben interferir**:
el plan 11 evitó a propósito tocar `set_always_on_top` porque esa bandera es del pin, y ese
acuerdo sigue en pie ahora que el pin además cambia el tamaño.

## 4. Cambios por fichero

- **`scripts/gen-tray-icons.mjs`**: fotogramas de la animación.
- **`src-tauri/icons/tray/`**: PNG generados.
- **`src-tauri/src/lib.rs`**: ciclo de animación ligado al estado del tray.
- **`src/App.tsx`**: modo mini, secuencia de redimensionado, región de arrastre.
- **`src/App.css`**: estilos de la tira mini.

## 5. Contratos

Sin comandos nuevos si el redimensionado se hace desde el frontend con la API de ventana
que ya se usa. La animación es interna al backend.

## 6. Migración

Ninguna. El pin ya existía; cambia lo que hace.

## 7. Plan de verificación

Tests (lo poco que es puro):
1. La secuencia de redimensionado pide las llamadas en el orden correcto en ambos sentidos.
2. El formateo `MM:SS` del tiempo transcurrido.
3. La animación solo produce fotogramas en estado de grabación, y ninguno en pausa o reposo.

Manual (casi todo lo es):
4. Fijar durante una grabación: la ventana se encoge, se queda encima de una llamada a
   pantalla completa, y se puede arrastrar.
5. Desfijar devuelve exactamente a 472×240.
6. La onda de la tira se mueve con la voz.
7. El icono del tray anima al grabar, se queda quieto en pausa y vuelve al de reposo al
   parar.

## 8. Riesgos y estimación

**Estimación: S/M**, casi todo UI.

- **Medio — el orden de `setMinSize`/`setSize`** (§3.1). Si se invierte, la ventana se queda
  a 360×200 y parece que el modo mini "no funciona", sin ningún error.
- **Medio — dos sitios llamando a `set_icon`.** Si la animación no pasa por el estado del
  tray, al parar puede quedarse el último fotograma de grabación pegado.
- **Bajo — coste de la animación.** Un `set_icon` cada 400 ms es despreciable, pero conviene
  no dejar el hilo vivo cuando no se graba.
