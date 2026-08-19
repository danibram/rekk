# 16 · Transcripción en vivo mientras se graba

> Depende del plan **15**: el troceado por pausas usa el `WhisperVadContext` y el modelo
> Silero que aquel plan pone en disco. Sin él este plan cae al ventaneo fijo de §3.3(a),
> que produce texto peor.

## 1. Objetivo

Ver el transcript aparecer mientras la grabación corre, sin esperar a pararla y sin
tocar el camino que produce el artefacto definitivo.

## 2. Estado actual

Todo el decode es posterior al fichero. `transcribe_recording` (`lib.rs:1606`) llama a
`whisper::transcribe` (`whisper.rs:964`), que lee un WAV/FLAC **ya cerrado** con
`read_audio_as_channel_16k_f32` (`whisper.rs:1231`). Mientras se graba no hay ninguna
inferencia en marcha.

Lo que sí existe ya, y es la mitad del trabajo:

- **Las muestras separadas por canal, listas, justo antes de escribirse.** En el bucle de
  escritura, `decimators.last_blocks()` devuelve `mic_ds` y `sys_ds` a
  `STORAGE_SAMPLE_RATE` (24 kHz), y se escriben intercalados dentro de `if !paused`
  (`lib.rs:2276-2290`, y el camino no-macOS en `lib.rs:2339-2350`). No hace falta releer
  el fichero ni duplicar el resampler: el punto de derivación ya está ahí.
- **La fila `LIVE` en el drawer de ficheros** (`App.tsx:2244-2257`), que llama a
  `openLiveTranscript` (`App.tsx:1697`) y abre la vista de transcript con
  `activeFile: null`. Hoy solo sirve para mirar el streaming de una transcripción
  posterior; es exactamente el hueco donde entra esto.
- **El patrón de streaming Rust → JS**, ya usado por segmentos, progreso, resumen y
  encode.

Y el obstáculo principal: **`CACHED_MODEL` es un único slot global**
(`whisper.rs:302`), y `transcribe_pass` **mantiene su lock durante todo el `full()`**
(`whisper.rs:753-845`). Dos decodes no pueden coexistir tal como está el código.

## 3. Diseño

### 3.1 El callback de audio no hace inferencia. Nunca.

Un stall en el hilo de audio es un agujero en la grabación —la razón por la que
`encode.rs` no comprime ahí— así que la única cosa nueva dentro del bucle de escritura es
un `extend` sobre un buffer:

```rust
static LIVE_BUF: Lazy<Mutex<VecDeque<f32>>> = Lazy::new(|| Mutex::new(VecDeque::new()));
```

Se alimenta con las mismas `mic_ds` que se escriben al WAV, dentro del mismo
`if !paused` (`lib.rs:2276`), y solo si el vivo está activo (`LIVE_ACTIVE`, un
`AtomicBool` comprobado antes de pedir el lock). Un hilo *worker* aparte lo drena.

**Cap del buffer.** Si el worker no da abasto —modelo grande, máquina cargada— el buffer
crecería sin fin. Política: al pasar de **90 s** de audio acumulado se descarta lo más
antiguo y se cuenta el descarte. Esto es correcto porque el vivo es un adelanto y el
fichero en disco es el artefacto: perder texto en pantalla es aceptable, perder audio no
lo sería. El descarte se hace visible (§3.6, estado `lagging`) en vez de disimularlo.

### 3.2 Serialización de la inferencia, y un slot de caché propio

Dos decisiones que van juntas:

- **Slot separado:** `LIVE_MODEL: Mutex<Option<CachedModel>>`, hermano de `CACHED_MODEL`.
  Compartirlo provocaría una guerra de desalojos: el vivo con `base` y una transcripción
  con `small` se expulsarían mutuamente en bucle (`whisper.rs:694-707`). El coste es la
  RAM del modelo pequeño (~150 MB con `base`), que es el precio correcto por no reescribir
  la caché.
- **Un lock global de inferencia:** `INFERENCE_LOCK: Mutex<()>`, tomado alrededor de cada
  `full()`, tanto en vivo como en el camino posterior. El plan 01 §3.6 ya descartó la
  concurrencia sobre el backend Metal, y dos contextos distintos no son evidencia de que
  sea seguro. Consecuencia explícita y aceptada: **mientras corre una transcripción
  posterior, el vivo se queda esperando y descarta audio viejo** (§3.1). En la práctica no
  se solapan —no se transcribe mientras se graba— pero el caso existe (REDO de una
  grabación antigua mientras se graba otra) y aquí queda definido en vez de ser una
  carrera.

### 3.3 Troceado: por pausas, no por reloj

Dos formas de decidir qué trozo se decodifica:

**(a) Ventana fija** cada 5–10 s con solape. Simple, y corta a mitad de palabra: el
decoder recibe fragmentos sin frase completa y el texto sale peor, con palabras partidas
y repetidas en el solape.

**(b) Cortar en las pausas** con el VAD del plan 15, usando el camino autónomo de
`whisper-rs` (`WhisperVadContext::detect_speech` + `segments_from_probs`,
`whisper_vad.rs:143-171`) sobre el buffer, y decodificar solo tramos de habla cerrados.

Se elige **(b)**, y es la razón del orden de los planes: da segmentos con frase completa,
evita gastar GPU en el silencio (que en una reunión es la mayor parte), y el modelo VAD ya
está en disco. La regla concreta:

- Acumular. Correr el VAD sobre lo acumulado.
- Decodificar cuando haya un tramo de habla **cerrado** (≥300 ms de silencio detrás) cuya
  duración sea ≥2 s. Consumir del buffer exactamente ese tramo.
- Un tramo aún abierto se deja para la vuelta siguiente, con el tope de
  `max_speech_duration_s` de §3.4 del plan 15 para que un monólogo no espere sin fin.
- **(a) es el fallback** si no hay modelo VAD en disco: peor texto, pero el vivo funciona.

El resampleo 24 kHz → 16 kHz reutiliza el camino que ya existe en `whisper.rs` para
lectura de fichero; no se escribe un segundo resampler.

### 3.4 Solo el canal del micro

En v1 el vivo transcribe **solo `mic_ds`**, y es una decisión de producto:

- Dos decodes en vivo doblan el coste sobre un backend que ya se usa secuencialmente a
  propósito (`whisper.rs:1002-1004`).
- El caso de uso real del vivo es *"¿me está pillando?"* y *"¿qué acabo de decir?"*, no
  leer a los demás en tiempo real —para eso está el transcript completo al parar.
- El canal de sistema es el que arrastra el AEC y su latencia, y el que puede reintroducir
  eco en el trozo decodificado.

Los segmentos en vivo llevan `speaker: "me"`, coherente con `SPEAKER_ME`
(`whisper.rs:111`). Un toggle "mic / mic+sistema" se deja para cuando §7.2 dé el coste
real medido; ampliar es fácil, y hacerlo antes de medir es adivinar.

### 3.5 Modelo propio para el vivo

`config.whisper.model` puede ser `large-v3` (`whisper.rs:76`), que no va a tiempo real en
ninguna máquina razonable. El vivo usa su propio ajuste:

- `config.whisper.live_model`, default **`base`**.
- Si ese modelo no está descargado, el vivo **no arranca**: un aviso una vez, no un error
  y no una descarga sorpresa de cientos de megas al pulsar grabar.
- Cambiarlo no toca `config.whisper.model`: el mismo principio que el plan 10 §3.4 fijó
  para el selector de REDO.

### 3.6 Eventos nuevos, no reutilizar `transcript-segment`

`transcript-segment` (`whisper.rs:804`) lleva `path` y el frontend lo acumula en la vista
de transcript de ese fichero (`App.tsx:575`). Emitir el vivo por ese canal mezclaría el
adelanto con una transcripción real —y con el REDO— sobre el mismo estado. Eventos nuevos:

| Evento | Payload | Cuándo |
|---|---|---|
| `live-segment` | `{ index, start, end, text }` | por cada tramo decodificado; `start`/`end` en segundos desde el inicio de la grabación |
| `live-status` | `{ state, lag_ms }` con `state: "off" \| "warming" \| "listening" \| "decoding" \| "lagging"` | en cada cambio de estado |

Nombres nuevos ⇒ un frontend que no los escuche sigue funcionando igual que hoy.

Los timestamps se calculan a partir de **muestras consumidas**, no de reloj de pared: es
el mismo criterio que usa el detector de inactividad (`lib.rs:2152-2155`) y es lo único
que mantiene el vivo cuadrado con las marcas y con el transcript final cuando un callback
se retrasa.

### 3.7 Nada del vivo se escribe al sidecar

Los segmentos en vivo **no** entran en `TranscriptDoc`. Vienen de un modelo pequeño, sin
contexto global y sin el canal de sistema, y el sidecar es el contrato del que comen los
exports, el webhook y el resumen (`00-CONTEXT.md`). Meter texto de peor calidad ahí
contaminaría a cuatro consumidores.

Al parar, los segmentos en vivo se quedan en pantalla marcados como provisionales, con el
botón TRANSCRIBE que ya existe. Es el flujo de hoy, ahora con algo que leer mientras se
decide.

**Alternativa descartada — escribir el vivo al sidecar y dejar que la pasada posterior lo
sobrescriba:** rompe la regla de "nada a medias en el sidecar" que `transcribe` sostiene
al no escribir nada si se cancela (`whisper.rs:1027-1031`), y deja un estado en el que
`has_transcript` es cierto con un texto que nadie querría exportar.

### 3.8 Opt-in, con el coste dicho

`config.whisper.live_enabled`, default **off**. No es timidez: el vivo mantiene la GPU
trabajando durante toda la grabación, y el escenario típico es un portátil a batería en
una reunión de dos horas. El toggle en Setup dice el coste en una línea; quien lo quiera,
lo enciende.

### 3.9 Ciclo de vida

- **`start_recording`** (`lib.rs:1266`): si `live_enabled` y el `live_model` está en
  disco, `LIVE_ACTIVE = true`, se limpia `LIVE_BUF` y se lanza el worker.
  `live-status: "warming"` hasta que el modelo esté cargado, luego `"listening"`.
- **Pausa:** el tap vive dentro del `if !paused` que ya gatea la escritura
  (`lib.rs:2276`), así que se pausa gratis, sin código nuevo.
- **`stop_recording`** (`lib.rs:1432`): `LIVE_ACTIVE = false`, el worker termina el tramo
  que tenga entre manos y sale, `live-status: "off"`. El worker debe salir **antes** de
  que `spawn_conversion` (`lib.rs:1511`) toque el fichero, y no comparte nada con él
  —solo lee el buffer en memoria—, así que basta con no dejarlo huérfano.
- **`recording-failed`** (`lib.rs:1099`): el worker se para igual.

### 3.10 UI

- La fila `LIVE` ya existe y ya abre la vista; ahora esa vista se alimenta de
  `live-segment` cuando `recState === "rec"`.
- Las líneas reutilizan `.t-line` con la clase `speaker-me` que ya existe
  (`App.tsx:3017`), más una clase de "provisional" que baje la opacidad. Sin paletas
  nuevas, sin cambiar `WINDOW_OPEN` (`App.tsx:89`).
- En la tira LCD, el estado del vivo ocupa el hueco donde va el porcentaje de
  transcripción (`App.tsx:2030-2038`), igual que el plan 01 §3.10 resolvió el indicador
  de pasada: sin añadir ancho.
- El indicador `lagging` es visible a propósito. Que el usuario sepa que el adelanto va
  con retraso —y que el fichero no— es mejor que un texto que se para sin explicación.

## 4. Cambios por fichero

- **`src-tauri/src/live.rs`** (nuevo): `LIVE_BUF`, `LIVE_ACTIVE`, `LIVE_MODEL`,
  `INFERENCE_LOCK`, el worker, el troceado por VAD y el fallback de ventana fija, y los
  dos eventos. Módulo propio y no dentro de `whisper.rs` porque este es el único código de
  la app que decodifica *mientras* se captura; mezclarlo con el camino de fichero haría
  ilegible el que ya funciona.
- **`src-tauri/src/whisper.rs`**: exponer lo reutilizable —carga de modelo en un slot
  dado, resampleo 24 k→16 k, construcción de `FullParams`— y tomar `INFERENCE_LOCK`
  alrededor del `full()` de `transcribe_pass` (`whisper.rs:843`).
- **`src-tauri/src/lib.rs`**: el tap en `write_stereo_samples` (`lib.rs:2276` y
  `lib.rs:2339`), arranque y parada del worker en `start_recording` / `stop_recording`,
  y los comandos nuevos en el `invoke_handler` (`lib.rs:3553`).
- **`src-tauri/src/config.rs`**: `live_enabled: bool` y `live_model: String` en
  `WhisperSettings`, con `#[serde(default = "…")]` y la misma cautela de §6 del plan 15.
- **`src/App.tsx`**: listeners de `live-segment` y `live-status`, estado del vivo,
  toggle y selector en Setup, indicador en la tira LCD.

## 5. Contratos

```rust
#[tauri::command]
pub fn set_live_settings(enabled: bool, model: String) -> Result<(), String>;

/// Estado actual, para que la UI se sincronice al abrir el drawer a media grabación
/// en vez de esperar al siguiente cambio de estado.
#[tauri::command]
pub fn live_status() -> LiveStatus;   // { state: String, lag_ms: u64 }
```

```ts
type LiveSegment = { index: number; start: number; end: number; text: string };
type LiveStatus  = { state: "off"|"warming"|"listening"|"decoding"|"lagging"; lag_ms: number };
```

## 6. Migración y compatibilidad

- Todo el camino existente queda intacto: si `live_enabled` es `false` (el default) no se
  ejecuta una línea nueva más allá de un `AtomicBool::load` por bloque de audio.
- Campos nuevos de config con `#[serde(default)]`, y `set_whisper_settings` mutando campo
  a campo — la misma trampa documentada en el plan 15 §6, ahora con dos campos más que
  perder.
- Grabaciones y sidecars no cambian de forma: el vivo no escribe a disco.
- El frontend antiguo ignora eventos que no escucha, así que backend nuevo con frontend
  viejo no rompe nada.

## 7. Plan de verificación

1. **El vivo aparece.** Encender el toggle con `base` descargado, grabar hablando en
   frases separadas por pausas de un segundo: las líneas deben aparecer a los pocos
   segundos de cada frase, no al final.
2. **Coste real.** Grabar 10 min con el vivo encendido y medir consumo y temperatura
   frente a los mismos 10 min sin él. Es el número que decide si §3.4 (mic+sistema) llega
   a existir.
3. **Sin agujeros en el audio.** Grabar 20 min con el vivo encendido, luego transcribir en
   frío: la duración del WAV/FLAC y el número de segmentos deben ser los de siempre. Esta
   es la prueba que importa: el vivo no puede degradar el artefacto.
4. **Retraso forzado.** Poner `live_model` en `large-v3` a mano en el config y grabar: debe
   pasar a `lagging`, descartar audio viejo, y **el fichero seguir intacto** (repetir la
   comprobación de 3).
5. **Solape con una transcripción.** Grabando con el vivo activo, lanzar un REDO de una
   grabación antigua: el vivo se detiene o se retrasa, ninguno de los dos decodes falla, y
   los dos resultados son correctos.
6. **Pausa y reanudación.** Pausar 30 s hablando: no deben aparecer líneas nuevas de ese
   tramo, y los timestamps posteriores a la reanudación deben seguir cuadrando con las
   marcas (`Cmd+Alt+M`) puestas después.
7. **Modelo ausente.** Borrar `base` y grabar: aviso una vez, la grabación arranca igual y
   no hay descarga sorpresa.
8. **Sin modelo VAD.** Borrar el Silero: el vivo cae a ventana fija, con texto peor pero
   funcionando, y el estado nunca queda en `warming`.
9. **Cierre limpio.** Parar la grabación mientras un tramo se está decodificando: el
   worker sale, llega `live-status: "off"`, y `encode-done` llega como siempre.
10. **Tests unitarios** del troceado: dado un vector de tramos de VAD, qué se decodifica y
    qué se deja para la vuelta siguiente; y del cálculo de timestamps a partir de muestras
    consumidas, incluida una pausa en medio.

## 8. Riesgos

- **Coste térmico y de batería.** El riesgo real de producto, no de código. Mitigado con
  el default `off`, el modelo pequeño y el coste dicho en la UI.
- **Contención de la inferencia.** `INFERENCE_LOCK` convierte una posible corrupción en
  una espera. La espera es visible (`lagging`); la corrupción no lo sería.
- **Expectativas de calidad.** El vivo con `base` escribe peor que `small` en frío. Si no
  se marca como provisional, se lee como una regresión de la app. De ahí §3.7 y la clase
  de opacidad en §3.10.
- **Deriva de timestamps** si algún día se cuenta con reloj de pared en vez de con
  muestras. Cubierto por §7.6.
- **El tap dentro del hilo de audio.** Es un `lock` + `extend`: si ese mutex se contendiera
  con el worker, el hilo de audio se bloquearía. Mitigación: el worker copia y suelta el
  lock inmediatamente, nunca decodifica con él tomado. Es la invariante más importante del
  plan y merece un comentario en el código, no solo aquí.

**Estimación: L.** Módulo nuevo con un hilo, un lock nuevo que atraviesa el camino ya
existente de transcripción, y la parte más delicada del repo (el callback de audio) tocada
—aunque sea con dos líneas.
