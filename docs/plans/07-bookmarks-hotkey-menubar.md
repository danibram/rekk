# 07 — Marcas, atajo global y menú de la barra de estado (tray)

> **Estado: implementado.** `MARKS`/`Mark`/`anchor_marks`/`write_minimal_sidecar` en
> `lib.rs`, sección `hotkeys` en `config.rs` (el plan `04` ya existía, así que se sumó
> ahí en vez de crearlo), `tauri-plugin-global-shortcut` + tray con menú en `run()`,
> botón de marca + sección SHORTCUTS + pills de marca en `App.tsx`. 16 tests nuevos
> (13 en `lib.rs::bookmark_tests`, 2 en `config.rs`, 1 en `whisper.rs`) — 46 en total
> pasando (`cargo test --lib`). Pendiente verificación manual (§7 del plan): registrar
> los 3 atajos con la app
> real en background, comportamiento de `Cmd+Q` vs. `prevent_close`, y los 4 estados
> de icono del tray a simple vista — todo lo que requiere el binario compilado y
> ejecutándose, no solo `cargo test`.
>
> Desviaciones respecto al plan escrito:
> - **§3.1**: el sidecar mínimo escrito por `stop_recording` pone `model`/`language` a
>   `""`, no a `null` como muestra el ejemplo del plan. `whisper::TranscriptDoc.model` y
>   `.language` son `String`, no `Option<String>`; un `null` literal ahí rompería la
>   deserialización la primera vez que `transcribe()` releyera el fichero, perdiendo en
>   silencio justo las marcas que esta escritura existe para proteger.
> - **§3.3 vs. §4**: el plan es contradictorio consigo mismo — §3.3 decide explícitamente
>   que el anclaje marca→segmento se recalcula en el momento de mostrarse y nunca se
>   persiste, pero §4 pide ejecutarlo dentro de `whisper::transcribe` "antes de volver a
>   escribir el sidecar". Se siguió §3.3 (mejor razonado, con alternativas descartadas)
>   y se ignoró esa frase de §4: `transcribe()` sigue sin tocar `marks[]` más allá de
>   preservarlo. El anclaje vive como función pura `anchor_marks` en `lib.rs`, con tests,
>   y se ejecuta en el comando `read_transcript_doc` en cada lectura — nunca se escribe
>   un índice de segmento a disco.
> - **§8 (iconos de tray)**: RESUELTO despues. Se generaron 4 template images monocromas
>   (`src-tauri/icons/tray/`) con `scripts/gen-tray-icons.mjs`, reutilizando el motivo de
>   forma de onda del logo. Cada estado tiene silueta propia — no la misma forma con otra
>   amplitud, que a 22 px es indistinguible de reojo. `update_tray_state` las conmuta y el
>   tray va en modo template para que macOS las recoloree segun tema.
> - **`Mark`/sidecar mínimo son cross-platform**, no `#[cfg(target_os = "macos")]`: en vez
>   de depender de `whisper::TranscriptDoc` (mac-only) desde `lib.rs`, se definió un
>   `MinimalSidecar` propio en `lib.rs` que solo coincide con el esquema en disco, sin
>   acoplar ese módulo al de whisper. `MARKS`/`mark_moment` funcionan también fuera de
>   macOS (graban igual con `cpal`), aunque en la práctica el resto de la app es mac-only.

> Depende del contrato compartido en `00-CONTEXT.md` (campo `marks[]` del sidecar) y
> reutiliza el módulo `src-tauri/src/config.rs` introducido por el plan `05` para
> persistir los atajos. Si `05` no está implementado todavía, este plan debe crear esa
> pieza mínima él mismo (ver §3.5).

## 1. Objetivo

Marcar momentos durante una grabación (botón + atajo), controlar la app sin tocar la
ventana con un atajo global y un icono en la barra de menú, y anclar esas marcas a los
segmentos de la transcripción cuando esta ocurre.

## 2. Estado actual

- **No existe ningún concepto de "marca" en el código.** Hay que crearlo desde cero.
- Estado global vía `once_cell::sync::Lazy` + átomos, mismo módulo `lib.rs:40-47`:
  `RECORDER`, `MIC_ENABLED`, `SYS_ENABLED` (el brief lo llama `SYSTEM_ENABLED`; el nombre
  real en código es `SYS_ENABLED`, `lib.rs:42`), `PAUSED`, `PAUSED_OFFSET_MS`,
  `PAUSED_BEGAN_AT_MS`, `AEC_ENABLED`. Es el patrón a seguir para el estado de marcas.
- El reloj efectivo de la grabación es `effective_elapsed_ms(started_at: Instant) -> u128`
  (`lib.rs:56-67`): resta a `Instant::now() - started_at` el tiempo pausado acumulado
  (`PAUSED_OFFSET_MS`) más, si está pausado ahora mismo, el tiempo transcurrido desde que
  empezó la pausa actual (`PAUSED_BEGAN_AT_MS`). **Cualquier timestamp de marca tiene que
  pasar por esta función, no por `Instant::now()` a pelo ni por reloj de pared** — si no,
  una marca capturada durante una pausa larga quedaría con un `at_ms` incoherente con el
  resto del audio.
- `start_recording` (`lib.rs:116-270`) resetea `PAUSED`/`PAUSED_OFFSET_MS`/
  `PAUSED_BEGAN_AT_MS` a cero al empezar (`lib.rs:129-131`) — el sitio natural para
  también vaciar el buffer de marcas de la grabación anterior.
- `stop_recording` (`lib.rs:273-305`) calcula `duration_ms` con `effective_elapsed_ms`
  (`lib.rs:280`), para el WAV (`writer.finalize()`, `lib.rs:295-298`) y devuelve
  `RecordingStopped { path, duration_ms }`. **No escribe ningún sidecar `.json` hoy.**
  Esto es relevante porque el sidecar (dueño: plan `02`, que a fecha de este plan no
  existe como fichero en `docs/plans/`) solo se escribiría, según el contrato, al
  transcribir — pero las marcas se capturan durante la grabación, mucho antes.
- `whisper::transcribe` (`whisper.rs:284-418`) es lo único que hoy escribe algo a disco
  al terminar (el `.txt`, `whisper.rs:400-401`) y emite `transcript-done`
  (`whisper.rs:403-410`). El callback de segmento (`whisper.rs:342-359`) calcula
  `start_timestamp`/`end_timestamp` en centisegundos y los emite por evento
  (`TranscriptSegment`, `whisper.rs:82-88`), **pero no los persiste**: `segments_buf`
  solo acumula `String` de texto (`whisper.rs:334, 356-358`), y lo que se escribe a disco
  es `full_lines.join("\n")` sin timestamps (`whisper.rs:398-401`). **Esto es una
  dependencia dura sobre el plan `02`**: el algoritmo de anclaje marca→segmento (§3.3)
  necesita `start`/`end` reales por segmento, que hoy se calculan y se tiran a la basura.
  No es un problema de este plan, pero hay que decirlo: sin que el plan `02` persista esos
  campos, el anclaje no tiene con qué trabajar.
- Ventana: `decorations: false`, `transparent: true`, `472×240` (`tauri.conf.json:14-22`).
  El botón de cerrar llama directamente a `getCurrentWindow().close()`
  (`App.tsx:667`) — no hay ningún `onCloseRequested`/`prevent_close` en el frontend, y
  `run()` (`lib.rs:960-987`) no registra ningún `on_window_event`. **Confirmado por
  inspección**: hoy, cerrar la ventana (el aspa) mata el proceso completo, porque es la
  única ventana y nada intercepta el cierre. Este plan cambia ese comportamiento (§3.6).
- `Cargo.lock` confirma que la crate `tauri` (v2.11.2) ya resuelve `tray-icon` como
  dependencia (`Cargo.lock:3706-3754`, entrada `"tray-icon"` en la línea 3748) porque es
  una *feature por defecto* de la crate y `Cargo.toml:26`
  (`tauri = { version = "2", features = ["macos-private-api"] }`) no desactiva los
  defaults. **No hace falta tocar `Cargo.toml` para usar tray** — solo para
  `tauri-plugin-global-shortcut`, que es un plugin externo aparte.
- No hay ningún icono monocromo/"template" en `src-tauri/icons/` — todos son iconos de
  app a color (`32x32.png` … `icon.icns`). Un tray icon de macOS bien comportado necesita
  assets dedicados (ver §8).

## 3. Diseño

### 3.1 Dónde viven las marcas mientras se grava (decisión central)

**Decisión: estado en memoria (`once_cell`, como el resto) durante la grabación, con
volcado a disco *inmediato* en `stop_recording` — no solo en el momento de transcribir.**

```rust
static MARKS: Lazy<Mutex<Vec<Mark>>> = Lazy::new(|| Mutex::new(Vec::new()));
// Mark { at_ms: u64, label: Option<String> } — mismos campos que marks[] del contrato.
```

- `start_recording` vacía `MARKS` (junto al reset de `PAUSED_OFFSET_MS`, `lib.rs:129-131`).
- El comando `mark_moment` empuja un `Mark` calculado con `effective_elapsed_ms` (§3.2).
- `stop_recording`, tras finalizar el WAV, **escribe un sidecar `.json` mínimo** —
  `<nombre>.json`, mismo esquema que el contrato de `00-CONTEXT.md` pero con los campos
  que aún no existen puestos a `null`/vacío:

  ```jsonc
  {
    "version": 1, "audio": "rek-....wav", "created_at": "...", "duration_ms": 1834000,
    "model": null, "language": null,
    "channels": { "mic": true, "system": true },  // refleja MIC_ENABLED/SYS_ENABLED
    "segments": [], "marks": [ /* MARKS drenado aquí */ ], "summary": null
  }
  ```

**Por qué esto y no las dos alternativas obvias:**

- *Alternativa A — guardar solo en memoria hasta transcribir*: descartada porque el
  brief mismo señala el caso: "¿qué pasa si el usuario nunca transcribe?". Si las marcas
  solo viven en `once_cell` hasta que alguien llama a `transcribe_recording`, cerrar la
  app (o que crashee) entre `stop_recording` y una transcripción que quizá nunca llegue
  se las lleva por delante. Inaceptable dado que el propio encargo pide explícitamente
  que no se pierdan.
- *Alternativa B — escritura incremental a disco en cada `mark_moment`*: descartada por
  ser más compleja sin beneficio real. `mark_moment` se llama con baja frecuencia
  (pulsaciones humanas, no un stream), así que no hay presión de rendimiento para
  evitar un buffer en memoria; escribir a disco en cada pulsación añade I/O y gestión de
  errores (¿qué pasa si falla a mitad de grabación?) a cambio de una garantía que
  `stop_recording` ya da de sobra (la grabación siempre termina en un `stop_recording`,
  salvo crash — ver riesgo en §8).
- **Consecuencia de la decisión elegida**: `stop_recording` se convierte en el primer
  escritor del sidecar `.json`. Esto **es una responsabilidad nueva que el plan `02`
  tiene que respetar**: cuando implemente la escritura de `segments[]`/`model`/
  `language` al transcribir, debe **leer el `.json` existente si lo hay y fusionar**
  (`model`, `language`, `segments` se rellenan; `marks` y `channels` se preservan tal
  cual), nunca sobreescribir el fichero entero desde cero. Se deja anotado aquí como
  contrato explícito hacia ese plan, igual que exige `00-CONTEXT.md` para cualquier
  ampliación del sidecar.

### 3.2 El reloj: `effective_elapsed_ms`, con offset retroactivo

`mark_moment` calcula:

```rust
let raw = effective_elapsed_ms(recorder.started_at);          // reloj efectivo, no de pared
let at_ms = raw.saturating_sub(RETRO_OFFSET_MS);               // RETRO_OFFSET_MS = 5_000
```

**Recomendación: offset retroactivo fijo de 5 s**, no configurable en esta primera
versión (mantener la superficie de UI pequeña). Justificación explícita del brief: la
gente pulsa el botón/atajo *después* de darse cuenta de que algo interesante pasó, nunca
antes. 5 s es un punto medio razonable entre "demasiado poco para compensar el tiempo de
reacción" y "demasiado, empieza a anclar a un momento anterior sin relación". Si
`at_ms < 5000` cuando se marca (segundos iniciales de la grabación), se clampa a `0` con
`saturating_sub`, nunca un `u64` negativo.

Marcar en pausa: si `PAUSED == true`, `effective_elapsed_ms` ya congela el reloj
efectivo en el instante en que empezó la pausa (no avanza mientras se está pausado,
`lib.rs:59-65`) — así que una marca pulsada durante una pausa cae, correctamente, en el
mismo instante para cualquier pulsación sucesiva dentro de esa misma pausa. Se documenta
explícitamente porque es fácil implementarlo mal usando reloj de pared por error.

### 3.3 Anclaje marca → segmento

Se ejecuta al transcribir (en el mismo punto donde el plan `02` genere `segments[]`),
sobre cada `Mark { at_ms }` ya presente en el sidecar (drenado ahí por `stop_recording`,
§3.1):

```
t = at_ms / 1000.0   // segundos, mismo eje que segment.start/end

1. Si existe un segmento con start <= t <= end → anclar ahí (caso normal).
2. Si no (t cae en un hueco entre dos segmentos, o antes del primero, o después del
   último):
   - distancia al segmento anterior (si existe) = t - anterior.end
   - distancia al segmento siguiente (si existe) = siguiente.start - t
   - anclar al de menor distancia; si solo existe uno de los dos lados, anclar a ese.
   - si no hay ningún segmento en absoluto (audio_seconds > 0 pero 0 segmentos
     reconocidos, p.ej. silencio), la marca queda con segment_index: null — se
     serializa igual en marks[] pero sin referencia de segmento, y el frontend la
     muestra con su timestamp crudo sin resaltar ningún párrafo del transcript.
```

Alternativa descartada: anclar siempre al segmento *siguiente* en caso de hueco (regla
más simple) → descartada porque, combinada con el offset retroactivo de 5 s (que ya
empuja la marca hacia atrás, hacia lo que se dijo antes), anclar siempre hacia delante
puede terminar señalando un fragmento sin relación cuando el hueco es largo (pausas de
silencio de varios segundos son comunes en audio real). La regla por distancia mínima es
igual de barata de calcular y da resultados más intuitivos en ambos sentidos del hueco.

Dónde se guarda la referencia: no se modifica `Mark` para llevar un índice de segmento
persistido (eso duplicaría estado que puede desincronizarse si el sidecar se
re-transcribe con otro modelo y los segmentos cambian). El anclaje **se recalcula en el
momento de mostrarse** — tanto en el frontend (al renderizar el drawer de transcript,
recorriendo `marks[]` contra `segments[]` ya cargados) como en cualquier exportador
futuro. Es una función pura `anchor_marks(marks, segments) -> Vec<(Mark, Option<usize>)>`
sin estado, barata de recalcular cada vez.

### 3.4 Etiquetar una marca: después, no en el momento

**Recomendación: la marca se captura como timestamp puro (sin texto) en el momento; la
etiqueta de texto se añade después, revisando el transcript.** Razonamiento, tomado
directamente de la restricción que ya impone el propio encargo: la ventana son 472×240px
y el atajo global tiene que funcionar con la app *en background* — pedir texto en el
momento exigiría robar el foco a la ventana activa del usuario (interrumpiendo una
llamada real) solo para escribir dos palabras. En vez de eso:

- `mark_moment` no acepta ningún parámetro de texto.
- En el drawer `transcript` (`App.tsx:994-…`), cada marca anclada se renderiza como una
  "pill" inline junto al segmento correspondiente (nueva clase `.mark-pill`, mismo
  espíritu que `.model-status`/`.setup-val`), con un campo de texto que aparece al hacer
  click — ahí, y solo ahí, se escribe el `label`. Se persiste con un comando
  `set_mark_label(path, index, label)` que reescribe el `marks[]` del sidecar.

Alternativa descartada: mini-prompt flotante justo tras pulsar el atajo, pidiendo texto
inmediatamente → descartada por la razón que da el propio brief (rompe el flujo, ventana
diminuta) y porque, viniendo de un atajo global, ni siquiera hay garantía de que la
ventana de Rekk esté visible en ese momento — habría que traerla al frente, lo que es
exactamente la interrupción que se quiere evitar.

### 3.5 Atajo global (`tauri-plugin-global-shortcut`)

Los tres pasos exigidos por `00-CONTEXT.md` (§ Permisos/capabilities):

1. **`src-tauri/Cargo.toml`**: `tauri-plugin-global-shortcut = "2"`.
2. **`package.json`**: `"@tauri-apps/plugin-global-shortcut": "^2"`.
3. **`src-tauri/capabilities/default.json`**: añadir `"global-shortcut:default"` al
   array `permissions` (`default.json:8-16`) — sin esto, `register`/`unregister` desde
   el lado Rust siguen funcionando (se llaman desde `run()`, no desde JS), pero si en el
   futuro se quisiera exponer registro de atajos desde el frontend directamente habría
   que añadir permisos más finos (`allow-register`, `allow-unregister`); de entrada, con
   toda la lógica de atajos viviendo en Rust (§ diseño de comandos abajo), el permiso por
   defecto del plugin es suficiente para lo que el propio backend necesita internamente
   sin pasar por el bus de IPC.

**Atajos por defecto** (elegidos para minimizar choque con macOS y con apps comunes —
Chrome usa `Cmd+Shift+R` para hard-reload, `Cmd+R` es "reload" en casi todo,
`Cmd+Space`/`Ctrl+Space` están reservados por Spotlight/cambio de fuente de entrada):

| Acción | Atajo por defecto |
|---|---|
| Empezar / parar grabación | `Cmd+Alt+R` |
| Pausar / reanudar | `Cmd+Alt+P` |
| Marcar momento | `Cmd+Alt+M` |

Nota importante: un atajo *global* se captura a nivel de sistema **antes** de llegar a
la app en foco — si se hubiera elegido `Cmd+Shift+R`, pulsarlo con Chrome en foco haría
que Rekk actúe y Chrome **no** recargue, lo cual sorprendería al usuario en cualquier
otra app que ya use esa combinación. Elegir combinaciones poco comunes (`Cmd+Alt+letra`)
minimiza ese choque, pero no lo elimina — de ahí la necesidad de detección de fallo:

- `register()` devuelve `Result`; si falla (la combinación ya está tomada por otra app,
  p.ej. Raycast/Alfred/BetterTouchTool), **no se ignora en silencio**. Se emite
  `shortcut-register-failed { action, shortcut }` y la UI lo muestra tanto como toast
  (si la ventana está visible) como una fila marcada en rojo en la nueva sección
  `SHORTCUTS` de Setup, con un botón "rebind" para capturar una combinación alternativa
  en el momento.
- Rebind: al pulsar "rebind", la fila entra en modo "pulsa la nueva combinación…"
  (sin librería de captura de teclado adicional — se apoya en el propio
  `tauri-plugin-global-shortcut`, registrando temporalmente un listener de "próxima
  tecla" o, más simple y sin dependencias nuevas, dejando que el usuario escriba la
  combinación en un input de texto con formato `Cmd+Alt+X` validado con una regex
  sencilla en el frontend — más tosco pero cero superficie nueva). Se recomienda esta
  segunda opción por simplicidad dado el tamaño del resto de la UI.

### 3.6 Tray + ventana sin decoración: comportamiento al cerrar

**Decisión: el botón de cerrar (aspa) oculta la ventana (`window.hide()`), no mata el
proceso. La app queda viva en el tray. Salir de verdad solo por el item "Quit" del menú
del tray (`app.exit(0)`).**

Justificación: el objetivo explícito de este plan es "control de la app sin tocar la
ventana" — un tray sin esa garantía (cerrar la ventana = matar la app) no cumple su
propio propósito: el usuario perdería el tray cada vez que cierra la ventana por
costumbre. Se implementa interceptando `WindowEvent::CloseRequested` en `run()` con
`.on_window_event(...)`, llamando a `api.prevent_close()` y `window.hide()` en su lugar.

**Ambigüedad no resuelta, marcada como riesgo a verificar (§8)**: en Tauri, no está
garantizado que `Cmd+Q` (terminar app, gesto estándar de macOS) se comporte distinto del
botón de cerrar a nivel de qué evento dispara — dependiendo de la versión de
`tauri-runtime-wry`, `Cmd+Q` puede acabar disparando el mismo `CloseRequested` que
interceptamos (con lo que `Cmd+Q` dejaría de cerrar la app, sorprendiendo al usuario
acostumbrado al gesto estándar de macOS) o puede ir por la vía de
`RunEvent::ExitRequested`/terminación de `NSApplication`, que no pasa por nuestro
handler de ventana. **No se puede afirmar el comportamiento sin probarlo en el binario
real** — se deja como paso explícito del plan de verificación (§7, paso 6) y, si `Cmd+Q`
queda atrapado por el `prevent_close()`, la mitigación es registrar un atajo/menú nativo
"Quit Rekk" separado que llame a `app.exit(0)` directamente en vez de depender de que
`Cmd+Q` acabe en el mismo camino que el aspa.

### 3.7 Icono del tray reflejando el estado

Estados a representar: `idle`, `recording`, `paused`, `transcribing`. Un
`static TRAY: OnceCell<tauri::tray::TrayIcon>` guarda el handle tras crearlo en `run()`
(mismo patrón `once_cell` que el resto del estado global). Se actualiza icono + tooltip
+ (de)habilitación de items del menú en cada uno de los puntos donde ya existe una
transición de estado explícita: `start_recording`, `stop_recording`, `pause_recording`,
`resume_recording` (todos en `lib.rs`), y `transcribe`/`transcript-done` en
`whisper.rs`. No se necesita polling — son exactamente los mismos puntos que ya emiten
eventos a la UI hoy.

Assets nuevos necesarios (fuera del alcance de "código" de este plan, pero bloqueante):
- `idle`/`paused`/`transcribing`: iconos "template" (monocromos, con canal alfa, sin
  color) — macOS los reinvierte automáticamente según el tema de la barra de menú
  (`is_template: true` en `TrayIconBuilder`).
- `recording`: se recomienda **romper deliberadamente** la convención "template" y usar
  un icono con un punto rojo, no monocromo — el patrón visual establecido por apps como
  QuickTime/Zoom para "se está grabando algo" es precisamente un indicador rojo que no
  se camufla con el tema del sistema; aquí es una señal de estado, no una decoración.
- Los iconos de `src-tauri/icons/` existentes (a color, pensados para el Dock/instalador)
  **no son reutilizables tal cual** para el tray — hacen falta 4 assets nuevos de
  16×16/32×32pt. Se deja como dependencia de diseño, anotada en riesgos (§8).

## 4. Cambios por fichero

- **`src-tauri/Cargo.toml`**: `+ tauri-plugin-global-shortcut = "2"`. (Tray no necesita
  entrada nueva, §2.)
- **`package.json`**: `+ "@tauri-apps/plugin-global-shortcut": "^2"`.
- **`src-tauri/capabilities/default.json`**: `+ "global-shortcut:default"` en
  `permissions`.
- **`src-tauri/src/config.rs`** (compartido con el plan `05`; si `05` no existe aún,
  este plan lo crea con solo la sección `hotkeys`): añadir
  `#[derive(Default)] struct HotkeysConfig { start_stop: String, pause_resume: String, mark: String }`
  con `#[serde(default = "...")]` para los valores por defecto de §3.5, y el campo
  `hotkeys: HotkeysConfig` en `AppConfig`.
- **`src-tauri/src/lib.rs`**:
  - Nuevo estado: `static MARKS: Lazy<Mutex<Vec<Mark>>>`, `static TRAY: OnceCell<TrayIcon>`.
  - `start_recording` (`lib.rs:129-131`): vaciar `MARKS`.
  - `stop_recording` (`lib.rs:273-305`): drenar `MARKS`, escribir sidecar `.json` mínimo
    (§3.1), actualizar icono del tray a `idle`.
  - `pause_recording`/`resume_recording` (`lib.rs:308-339`): actualizar icono del tray.
  - Nuevo comando `mark_moment()` (§3.2).
  - Nuevos comandos `get_hotkeys_config`/`save_hotkeys_config`/`set_mark_label`.
  - `run()` (`lib.rs:960-987`): `.plugin(tauri_plugin_global_shortcut::Builder::new()...)`,
    construcción del `TrayIconBuilder` con menú (Record/Stop, Pause/Resume, Mark, ──,
    Show, Quit) reutilizando las funciones ya existentes (`start_recording`,
    `stop_recording`, etc.) como handlers de los items del menú y del atajo global —
    **no se duplica lógica**, el tray y el atajo llaman a las mismas funciones que ya
    invoca la UI vía IPC. `.on_window_event(...)` con `prevent_close` + `hide` (§3.6).
    Registro de los 3 atajos leídos de `config::CONFIG.hotkeys` al arrancar, con
    manejo de fallo (§3.5).
- **`src-tauri/src/whisper.rs`**:
  - `transcribe` (`whisper.rs:284-418`): al escribir el resultado, leer el `.json`
    existente si lo hay (creado por `stop_recording`) y fusionar en vez de sobreescribir
    (§3.1); ejecutar el anclaje marca→segmento (§3.3) sobre `marks[]` antes de volver a
    escribir el sidecar. Actualizar icono del tray a `transcribing`/`idle`.
- **`src/App.tsx`**:
  - Botón "● mark" en la topbar (visible solo con `recState !== "idle"`), y su atajo
    mostrado como tooltip.
  - Nueva sección `SHORTCUTS` en `drawer === "setup"` (tras `WHISPER MODELS`): 3 filas
    (`setup-row`) con acción / combinación actual / botón "rebind", más una fila roja de
    error si `shortcut-register-failed` se disparó para esa acción.
  - `listen("mark-added", ...)` para feedback inmediato (flash visual en la tira LCD).
  - `listen("shortcut-register-failed", ...)` → toast + marca la fila en rojo.
  - Drawer `transcript`: renderizar `marks[]` anclados como `.mark-pill` junto al
    segmento correspondiente, con edición de `label` al click (§3.4).
- **`src/App.css`**: `.mark-pill`, fila roja en `.setup-row` (`.setup-row.error` o similar),
  estilo de "capturando atajo…".

## 5. Contratos

### 5.1 Comandos Tauri

```rust
struct Mark { at_ms: u64, label: Option<String> }  // == marks[] del contrato

#[tauri::command] fn mark_moment() -> Result<Mark, String>;
// Err("not recording") si RECORDER está vacío. Aplica RETRO_OFFSET_MS (§3.2). Empuja a
// MARKS y emite el evento `mark-added`.

#[tauri::command] fn get_hotkeys_config() -> HotkeysConfig;
#[tauri::command] fn save_hotkeys_config(config: HotkeysConfig) -> Result<Vec<String>, String>;
// devuelve la lista de acciones cuyo (re)registro falló, para que la UI las marque sin
// tener que esperar un evento aparte.

#[tauri::command] fn set_mark_label(path: String, index: usize, label: String) -> Result<(), String>;
// reescribe marks[index].label en <path>.json.
```

### 5.2 Eventos

```
mark-added                 Mark                              (lib.rs, al marcar)
shortcut-register-failed   { action: String, shortcut: String }  (al arrancar o al guardar)
```

### 5.3 Esquema del sidecar mínimo escrito por `stop_recording`

Igual que el bloque de ejemplo de §3.1 — reafirma exactamente los nombres de campo del
contrato de `00-CONTEXT.md`, sin renombrar ni quitar ninguno.

## 6. Migración / compatibilidad

- Grabaciones ya existentes (creadas antes de este plan): no tienen `.json`. Al abrirlas
  en el drawer `transcript`, `marks[]` se trata como `[]` — no se intenta "adivinar"
  marcas retroactivamente. `list_recordings` (`lib.rs:785-833`) no necesita cambios de
  esquema, pero si se quiere mostrar un contador de marcas en la lista de ficheros, hay
  que añadir una comprobación barata de existencia de `.json` (no parsear el contenido
  completo solo para contar, para no penalizar el listado con I/O extra por fichero —
  se puede diferir esa mejora a una iteración posterior).
- `delete_recording` (`lib.rs:875-…`) **debe extenderse** para borrar también
  `<path>.json` si existe — es exactamente la regla que impone `00-CONTEXT.md`
  ("cualquier sidecar nuevo debe ser contemplado en `delete_recording`"). Hoy solo borra
  el `.wav` (y presumiblemente el `.txt`, a confirmar leyendo el cuerpo completo de la
  función al implementar).
- Si el plan `02` llega después y encuentra un `.json` ya escrito por este plan, debe
  fusionar (§3.1) — se documenta aquí como contrato hacia ese plan, no se puede forzar
  desde este documento, solo advertir.
- `config.json` con `hotkeys: null` (versión vieja sin esta sección, p.ej. si el plan
  `05` se implementó antes sin que `07` existiera aún) → `#[serde(default)]` rellena con
  los defaults de §3.5 al deserializar; nunca falla la carga.

## 7. Plan de verificación

1. Grabar, pulsar "mark" tres veces en momentos distintos, parar **sin transcribir**,
   cerrar la app y volver a abrirla → confirmar que `<nombre>.json` existe en disco con
   las 3 marcas y `segments: []`.
2. Repetir el punto 1 pero pausando entre la segunda y tercera marca → confirmar que los
   `at_ms` no incluyen tiempo de pausa (usar el timestamp exacto del click y comparar
   contra `duration_ms` final).
3. Transcribir esa misma grabación → confirmar que las 3 marcas aparecen ancladas a
   segmentos razonables en el drawer `transcript`, con el offset retroactivo de 5 s
   visible (la marca cae ~5s antes del instante real de la pulsación).
4. Forzar un hueco: marcar durante un silencio largo (pausa en el habla, no pausa de
   grabación) y confirmar que ancla al segmento más cercano por distancia, no siempre al
   siguiente.
5. Cambiar el foco a otra app (Notas, Chrome…), pulsar `Cmd+Alt+R` → confirmar que Rekk
   empieza a grabar sin traer la ventana al frente. Repetir con `Cmd+Alt+M` durante la
   grabación.
6. **Verificar explícitamente el comportamiento de `Cmd+Q`** (§3.6): con la ventana
   abierta, pulsar `Cmd+Q` y comprobar si la app termina de verdad o queda oculta en el
   tray. Documentar el resultado observado y decidir si hace falta el menú nativo
   "Quit Rekk" alternativo.
7. Cerrar la ventana con el aspa → confirmar que el icono del tray sigue presente y que
   un click en "Show" la vuelve a mostrar en el mismo estado (grabando/pausada/idle) en
   que estaba.
8. Registrar intencionadamente `Cmd+Alt+R` en otra app (o simularlo re-registrando desde
   una segunda instancia) antes de abrir Rekk → confirmar que aparece
   `shortcut-register-failed` y la fila en Setup se marca en rojo con opción de rebind,
   en vez de fallar en silencio.
9. Comprobar los 4 estados del icono del tray (idle/recording/paused/transcribing) se
   ven distintos a simple vista, en modo claro y oscuro de macOS.
10. Borrar una grabación con `.json` desde el drawer de ficheros → confirmar que el
    `.json` también desaparece del disco.

## 8. Riesgos y estimación

- **Riesgo — dependencia dura con el plan `02`**: el anclaje marca→segmento (§3.3)
  necesita `start`/`end` reales por segmento; hoy `whisper.rs` los calcula y los
  descarta (`whisper.rs:334-358`). Sin que `02` los persista, el anclaje no tiene datos
  reales con los que trabajar — bloqueante para probar §7.3-4 de verdad, no solo en
  papel.
- **Riesgo — assets de icono**: se necesitan 4 iconos de tray nuevos (monocromos +
  variante roja para "recording"), que no existen en el repo y no son responsabilidad
  de este plan generar (es trabajo de diseño, no de código) — bloqueante de facto para
  cerrar §7.9 aunque el código esté listo.
- **Riesgo — colisión de atajos globales**: `Cmd+Alt+R/P/M` se eligieron por baja
  probabilidad de choque, pero no hay garantía frente a herramientas de productividad
  del propio usuario (Raycast, Alfred, BetterTouchTool, Karabiner) — mitigado por
  detección de fallo + rebind (§3.5), no eliminado.
- **Riesgo — ambigüedad `Cmd+Q` vs `prevent_close`** (§3.6): comportamiento no verificable
  sin compilar y probar en macOS real; puede requerir un segundo mecanismo de salida.
- **Riesgo — crash entre `mark_moment` y `stop_recording`**: si la app crashea a mitad
  de grabación (no un cierre limpio), las marcas en `MARKS` nunca se drenan a disco
  porque `stop_recording` no llega a ejecutarse — mismo riesgo que ya existe hoy para el
  propio WAV en caso de crash (no llega a `finalize()`). Se acepta como riesgo
  preexistente de la arquitectura actual, no exclusivo de este plan.
- **Estimación**: **L**. Son tres features con superficie propia (persistencia +
  anclaje de marcas; plugin externo + UI de rebind + manejo de fallo; tray con 4 estados
  + semántica de cierre de ventana), cada una viable de partir en su propio commit/PR
  aunque se documenten juntas por compartir superficie de "control sin tocar la
  ventana".
