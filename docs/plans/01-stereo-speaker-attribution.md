# 01 — Atribución de hablante por canal estéreo (mic=L, sistema=R)

> **Estado: implementado**, junto con el plan 02. Tests en `whisper.rs`.
> Pendiente verificación manual: grabar, transcribir y comprobar la atribución real.
>
> Desviaciones respecto a lo planificado:
> - **§3.4 (bajar a 24 kHz) NO se aplicó.** Se graba estéreo a 48 kHz, como el propio
>   plan permitía aplazar. El radio de impacto (AEC, ScreenCaptureKit, resampler) no
>   justifica meterlo en el mismo lote. Coste: ~691 MB/hora.
> - **Ganancia de 0.72 → 1.0 por canal.** El 0.72 era headroom contra el clipping al
>   sumar dos fuentes en un canal. Sin suma no puede haber clipping (la fuente ya viene
>   en [-1, 1]), así que atenuar solo costaba ~3 dB en cada grabación. Revertible en una
>   línea (`lib.rs`, `mic_gain`/`sys_gain`) si prefieres el nivel anterior.
> - **Consecuencia no contemplada en el plan**: al reproducir el WAV en QuickTime, tu voz
>   suena solo por el canal izquierdo y la del otro solo por el derecho. El fichero es
>   correcto para la máquina, incómodo para el oído. La app no tiene reproductor, así que
>   solo afecta a quien abra el `.wav` desde Finder.

## 1. Objetivo

Grabar mic y audio de sistema en canales separados de un WAV estéreo para poder
transcribir cada canal por separado y atribuir cada segmento a `me` o `them` sin
diarización ni modelo extra.

## 2. Estado actual

El pipeline mezcla ambas fuentes en una sola muestra mono antes de escribir a disco,
lo cual hace la separación **irreversible**:

- `start_recording` (`lib.rs:116`) crea el `hound::WavSpec` con `channels: 1` (`lib.rs:168-173`)
  y pasa `TARGET_SAMPLE_RATE = 48_000` (`lib.rs:35`).
- `build_mic_stream` (`lib.rs:535`) es el callback de CPAL sobre el dispositivo de
  entrada; por cada bloque de audio llama a `write_mixed_samples` (`lib.rs:590`), que
  es donde ocurre todo lo relevante:
  - En macOS (`lib.rs:624-689`) acumula el mic en `mic_buf` y procesa en bloques de
    `AEC_FRAME_SIZE = 480` muestras (10 ms a 48 kHz, `lib.rs:50`). Por cada bloque:
    extrae `AEC_FRAME_SIZE` muestras de mic, hace **pop** de otras tantas del
    `VecDeque<f32>` de `SharedSystemAudio` (`system_audio.samples`, rellenando con
    `0.0` si el deque está corto — `lib.rs:646`, `unwrap_or(0.0)`), aplica AEC al
    bloque de mic usando el bloque de sistema como referencia ya consumida por
    `process_render_frame` en `system_audio.rs:121`, y finalmente escribe
    `mic_block[i] * mic_gain + sys_block[i] * sys_gain` como una sola muestra
    (`lib.rs:668-677`).
  - Los gates `MIC_ENABLED` (`lib.rs:41`) / `SYS_ENABLED` (`lib.rs:42`, el nombre real
    en código es `SYS_ENABLED`, no `SYSTEM_ENABLED` como dice `00-CONTEXT.md:77`) se
    aplican como **ganancia 0.0**, no como omisión de escritura: la muestra se sigue
    escribiendo, pero silenciada (`lib.rs:620-621`). **Confirmo esta política también
    para el modo estéreo** (ver Diseño).
- El audio de sistema llega de un hilo aparte: `SystemAudioCapture::start`
  (`system_audio.rs:29`) registra un handler de ScreenCaptureKit que, por cada
  `CMSampleBuffer`, downmixea a mono, alimenta el buffer *far-end* del AEC
  (`system_audio.rs:112-124`) y **acumula** en `state.samples` con un techo de
  `max_buffered = sample_rate * 3` (3 s, `system_audio.rs:58,130-132`) — si el hilo de
  mic no consume a tiempo, el exceso se descarta por el frente (`pop_front`), no por el
  final, así que el sistema recibe los cortes más antiguos, no un exceso ilimitado.
  El mic es efectivamente el reloj: el `VecDeque` de sistema es el búfer intermedio.
- `read_wav_as_mono_16k_f32` (`whisper.rs:424`) abre el WAV, lee `spec.channels` y si
  `channels > 1` promedia todos los canales (`whisper.rs:453-459`) antes de resamplear
  48 kHz → 16 kHz (boxcar 3:1, `whisper.rs:461-476`, o interpolación lineal genérica
  para otros ratios, `whisper.rs:478-487`). No hay forma de pedir "solo el canal L".
- `TranscriptSegment` (`whisper.rs:82-88`) no tiene `speaker` ni `channel`; `index` es
  un contador global (`AtomicUsize`, `whisper.rs:335,347`) incrementado dentro del
  callback de una única pasada `state.full()` (`whisper.rs:390-392`).
- `transcribe` (`whisper.rs:284`) hace una sola pasada: `load_model` + `create_state` +
  `full()`. El modelo vive en `CACHED_MODEL: Lazy<Mutex<Option<CachedModel>>>`
  (`whisper.rs:124`), con un solo `WhisperContext` por modelo cargado.

## 3. Diseño

### 3.1 Formato del WAV: estéreo entrelazado, L=mic, R=sistema

Cambiar `WavSpec.channels` de `1` a `2` en `start_recording` (`lib.rs:168-173`) y hacer
que el callback de mic escriba **dos muestras intercaladas** (`L, R, L, R, …`) en vez de
una mezclada. hound ya soporta esto: basta llamar `write_sample` dos veces por frame en
el orden L, R (hound infiere el frame a partir del recuento de canales del spec, no
necesita una API distinta).

**Alternativa descartada — dos ficheros mono (`*.mic.wav` + `*.sys.wav`):** evita el
problema de sincronía al no forzar interleaving, pero duplica el manejo de ficheros en
`list_recordings`, `delete_recording`, `reveal_recording`, y en `whisper.rs` habría que
abrir dos WAVs y casar sus timestamps por separado (dos relojes en vez de uno). El WAV
estéreo mantiene un único reloj de muestra compartido por construcción, que es
justo la propiedad que se necesita para el merge por timestamp del punto 3.5. Se descarta.

**Alternativa descartada — metadato de balance L/R sin tocar el mezclado:** insuficiente,
porque el objetivo explícito es poder transcribir cada fuente por separado; una mezcla
con balance sigue siendo irreversible para whisper.

### 3.2 Sincronía mic/sistema en el nuevo escritor estéreo

El mic sigue siendo el reloj. En macOS el bloque relevante es
`lib.rs:639-682` (`while buf.len() >= AEC_FRAME_SIZE`): hoy ya resuelve el problema de
"qué pasa si el buffer de sistema va vacío" con `unwrap_or(0.0)` por muestra
(`lib.rs:646`) — es decir, **ya existe una política de relleno con silencio**. La
propuesta es mantenerla explícitamente para el canal R:

- Por cada bloque de `AEC_FRAME_SIZE` muestras de mic, se extraen las mismas
  `AEC_FRAME_SIZE` muestras de `system_audio.samples`; las que falten (deque corto o
  vacío, p. ej. arranque en frío o system audio no disponible) se rellenan con `0.0`.
- Si `SystemAudioCapture::start` falló (rama `Err`, `lib.rs:237-240`, típico si no hay
  permiso de Screen Recording), el canal R se escribe **enteramente en silencio**
  durante toda la grabación — no se degrada a mono ni se omite el canal. Así el WAV
  siempre es estéreo y predecible para el paso de transcripción y para cualquier
  reproductor.
- El sistema no tiene ni voz ni retraso acumulado indefinido porque
  `max_buffered` en `system_audio.rs:58` limita el rezago a 3 s; un rezago mayor a eso
  ya indica un problema de scheduling del hilo de mic que hoy también existiría en la
  mezcla — no es un caso nuevo que este plan introduzca, solo lo hace visible por canal.
- En la rama no-macOS (`lib.rs:691-716`, actualmente sin AEC ni bloques de 10 ms,
  consumo muestra a muestra) el mismo `pop_front().unwrap_or(0.0)` cubre el caso.
  Esta rama es best-effort y no es el objetivo del proyecto (captura solo macOS por
  restricción de diseño), pero no debe romper la compilación cruzada.

**Alternativa descartada — timestamps por muestra con reconciliación a posteriori:**
más preciso ante jitter real de ScreenCaptureKit, pero AEC ya exige alineación
muestra-a-muestra hoy (el render/far-end debe coincidir en el tiempo con el capture
para cancelar eco), así que si hubiera desincronía real ya estaría rompiendo el AEC
actual. No hay evidencia de que sea necesario un mecanismo nuevo; se descarta por
sobre-ingeniería.

### 3.3 Gates: silenciar, no omitir (para el canal, igual que hoy para la mezcla)

Si `MIC_ENABLED=false`, el canal L se escribe a `0.0` en vez de `mic_block[i]` (gain 0);
si `SYS_ENABLED=false`, el canal R se escribe a `0.0`. **No se salta la escritura de la
muestra** — mantener los dos canales del mismo largo es obligatorio para que la
sincronía de timestamps entre canales siga siendo trivial (posición de muestra ÷
sample_rate). Es la extensión natural de la política ya vigente en `lib.rs:620-621`
(gain 0.0 en vez de gate booleano de escritura).

### 3.4 Coste en disco y sample rate

Estéreo a 48 kHz/16 bit: `2 canales × 2 bytes × 48000 = 192 000 B/s` ≈ **691 MB/hora**
(el doble de los ~345 MB/hora actuales en mono a la misma tasa). Opciones evaluadas:

| Opción | MB/hora | Impacto en calidad de transcripción |
|---|---|---|
| Estéreo 48 kHz/16 bit (sin cambios de tasa) | ~691 | Ninguno: whisper resamplea a 16 kHz de todos modos |
| Estéreo 24 kHz/16 bit | ~345 | Ninguno práctico: whisper trabaja a 16 kHz; 24 kHz sigue por encima de Nyquist para voz (8 kHz de ancho de banda típico) |
| Estéreo 16 kHz/16 bit (grabar ya a la tasa de whisper) | ~230 | Se pierde el remuestreo controlado propio (boxcar 3:1) por el remuestreo de captura de CPAL/ScreenCaptureKit, y cualquier reproducción/exportación de audio calidad "llamada" se resiente perceptiblemente |

**Recomendación: bajar a 24 kHz para la grabación estéreo**, no 16 kHz. Motivo: whisper
igualmente re-muestrea a 16 kHz internamente y no hay pérdida de fidelidad relevante
para voz por debajo de 24 kHz, pero mantener el remuestreo final dentro de
`read_wav_as_mono_16k_f32` (ratio 24000/16000 = 1.5, ya cubierto por la rama de
interpolación lineal genérica de `whisper.rs:478-487`, ya que el boxcar 3:1 exige un
ratio de exactamente 3.0 y no aplicaría) preserva la separación de responsabilidades
actual. Esto exige cambiar `TARGET_SAMPLE_RATE` de 48 000 a 24 000
(`lib.rs:35`), lo cual también reduce a la mitad el coste de CPU del AEC (menos
muestras por segundo) y de todo el pipeline de mic. Impacto: cualquier código que
asuma "48 kHz" (comentarios en `whisper.rs:420-423`, `AEC_FRAME_SIZE` que sigue siendo
"10 ms" pero pasa de 480 a 240 muestras) debe revisarse. **Esto es un cambio con radio
de impacto amplio** (toca `webrtc-audio-processing::Processor::new`,
`SCStreamConfiguration::with_sample_rate`, `mic_stream_config.sample_rate`, y el
resampler de whisper) — se marca como riesgo en la sección 8, y se ofrece como
sub-tarea opcional independiente del resto de este plan (se puede aplazar y grabar
igual estéreo a 48 kHz mientras se decide).

**Alternativa descartada — comprimir a FLAC/Opus:** añadiría una dependencia nueva
(no está en la lista de "ya disponibles") y complicaría `hound::WavWriter` (que solo
escribe WAV PCM); fuera de alcance para este plan, se puede proponer en un plan futuro
de almacenamiento si el tamaño en disco resulta un problema real en uso.

### 3.5 Lectura de un canal para transcripción

`read_wav_as_mono_16k_f32` (`whisper.rs:424`) hace downmix por promedio
(`whisper.rs:453-459`) sin distinguir canales. Se añade un parámetro de selección sin
duplicar el resampler:

```rust
enum ChannelSel { Mixed, Left, Right }

fn read_wav_as_channel_16k_f32(path: &PathBuf, sel: ChannelSel) -> Result<Vec<f32>, String> {
    // ... igual hasta tener `raw: Vec<f32>` intercalado y `channels: usize` ...
    let mono: Vec<f32> = match sel {
        ChannelSel::Mixed if channels <= 1 => raw,
        ChannelSel::Mixed => raw.chunks(channels)
            .map(|f| f.iter().copied().sum::<f32>() / f.len() as f32)
            .collect(),
        ChannelSel::Left => raw.chunks(channels).map(|f| f[0]).collect(),
        ChannelSel::Right => raw.chunks(channels)
            .map(|f| *f.get(1).unwrap_or(&f[0])) // WAV mono legacy: R cae en L
            .collect(),
    };
    // resto de la función (resample) sin cambios, recibiendo `mono`
}
```

`read_wav_as_mono_16k_f32` se convierte en un *wrapper* de compatibilidad que llama a
la nueva función con `ChannelSel::Mixed`, así el resampler (boxcar 3:1 / interpolación
lineal, `whisper.rs:461-487`) no se duplica y el resto de callers no cambian.
`ChannelSel::Right` sobre un WAV mono legacy (1 canal) cae a leer el mismo canal que
`Left` — es el degradado natural y evita un `panic` por índice fuera de rango.

### 3.6 Transcripción de dos canales: secuencial, no concurrente

`CACHED_MODEL` guarda un único `WhisperContext` por modelo (`whisper.rs:119-124`), y
cada pasada crea su propio `state` con `ctx.create_state()` (`whisper.rs:315-318`).
whisper-rs documenta que un `WhisperState` no comparte mutabilidad con otro `state` del
mismo contexto a nivel de API Rust (cada uno tiene su propio buffer de trabajo), pero el
backend Metal (`whisper-rs` feature `metal`, `Cargo.toml:42`) usa una única cola/
contexto de GPU por proceso a través de bibliotecas de Apple que **no están
documentadas como thread-safe para inferencia concurrente** desde el lado de
whisper.cpp; hay reportes conocidos en el proyecto whisper.cpp de corrupciones y
crashes al ejecutar `full()` desde dos hilos sobre el mismo `ggml_metal_context`
subyacente. Verificar esto en tiempo de build no es viable sin tests de carga.

**Decisión: transcripción de los dos canales en pasadas secuenciales**, reutilizando el
mismo `CACHED_MODEL` (ya cacheado, así que la segunda pasada no re-carga el modelo,
solo crea un nuevo `state`). Es la opción conservadora pedida por el encargo.

**Alternativa descartada — dos pasadas concurrentes en threads separados:** ahorraría
~el tiempo de una pasada, pero el riesgo de corrupción de memoria en el backend Metal
compartido es un riesgo de estabilidad (crash de la app) para un ahorro de tiempo que el
modo "rápido" (3.7) ya cubre para quien lo necesite. Se descarta.

**Alternativa descartada — un `WhisperContext` por canal (cargar el modelo dos veces):**
duplicaría el uso de VRAM/RAM del modelo (hasta cientos de MB por instancia según el
preset) sin resolver el problema de fondo si el backend Metal global no es reentrante;
tampoco resolvería, solo lo ocultaría. Se descarta.

### 3.7 Modo "rápido": transcribir solo la mezcla

Se ofrece como opción explícita en `transcribe_recording` (parámetro nuevo, ver 5.1):
transcribir únicamente `ChannelSel::Mixed` (comportamiento actual, sin atribución de
hablante) cuando el usuario prioriza velocidad sobre saber quién dijo qué. **Se
recomienda que sea el modo por defecto para grabaciones donde `channels.system == false`
o `channels.mic == false`** (un canal está en silencio total, atribuir por canal no
aporta nada) y opcional en el resto de casos, expuesto en la UI de transcripción como un
toggle "atribuir hablante" junto al selector de idioma existente
(`App.tsx:1002-1015`, mismo patrón visual de píldoras).

### 3.8 Merge por timestamp

Cada pasada (L y R) produce su propia lista de segmentos con `start`/`end` en segundos
absolutos respecto al inicio del audio (igual que hoy, `whisper.rs:351-352`). El merge:

1. Etiquetar cada segmento de la pasada L con `speaker: "me"` y cada uno de la pasada R
   con `speaker: "them"`.
2. Concatenar ambas listas y ordenar por `start` ascendente (orden estable; en empate
   exacto, `me` antes que `them` — decisión arbitraria pero determinista).
3. Reasignar `index` como la posición en la lista ya fusionada y ordenada (contador
   global único, igual que hoy, pero ahora post-merge en vez de en el callback).
4. **Solapamientos** (ambos hablan a la vez): no se recorta ni se fusiona el texto — se
   mantienen como dos segmentos separados y consecutivos en la lista, cada uno con su
   `speaker`. Es la opción más honesta con lo que ocurrió (cruce de turnos real) y evita
   heurísticas de "quién habla más fuerte" que whisper no puede resolver sin acceso a
   los niveles de audio originales. El frontend los renderiza uno detrás de otro con su
   respectiva etiqueta; si sus rangos se solapan visualmente en una futura vista de
   timeline, ese es un problema de layout, no de datos.

**Alternativa descartada — diarización real por solapamiento (recortar el segmento más
corto):** técnicamente posible comparando `start`/`end`, pero destruye texto transcrito
real; el objetivo del plan es evitar exactamente ese tipo de heurística con pérdida.
Se descarta.

### 3.9 Streaming en vivo: contrato de eventos por canal

Hoy `transcript-segment` se emite dentro del callback de una única pasada
(`whisper.rs:342-359`) con `index` como contador global creciente. Con dos pasadas
secuenciales, el frontend recibiría primero **todos** los segmentos de L y luego todos
los de R, fuera de orden temporal si se mostraran tal cual. El contrato nuevo:

- `TranscriptSegment` gana dos campos: `speaker: Option<&'static str>` (`"me"` |
  `"them"` | `None` para compatibilidad mono) y `channel_index: usize` (posición dentro
  de su propia pasada, estable, para que el frontend pueda reconciliar si hiciera falta
  reordenar). `index` deja de ser un contador global cruzado entre pasadas — pasa a ser
  el índice **final tras el merge**, que solo se conoce cuando ambas pasadas terminan.
- Para no perder la ventaja de "streaming" del diseño actual (el usuario ve texto
  aparecer mientras transcribe), el frontend recibe los segmentos en el orden real de
  llegada (L completo, luego R) etiquetados por `speaker`, los acumula en dos listas
  separadas en memoria, y solo al recibir `transcript-done` de la **segunda** pasada
  hace el merge-and-resort visible de golpe (recalcula `index` a partir del array ya
  fusionado). Antes de eso, muestra los segmentos de L a medida que llegan (ya con la
  etiqueta `me`) como adelanto — es preferible a no mostrar nada durante la primera
  mitad del tiempo total de transcripción.
- `transcript-started` y `transcript-done` (`whisper.rs:91-95,112-117`) ganan un campo
  `pass: "left" | "right" | "mixed"` para que el frontend sepa en qué pasada está y
  pueda, por ejemplo, mostrar "transcribiendo tú… (1/2)" en la tira LCD.
- Compatibilidad: cuando se transcribe en modo rápido (3.7) o un WAV mono legacy, solo
  hay una pasada con `pass: "mixed"` y `speaker: null` en todos los segmentos — el
  frontend actual, que ignora campos desconocidos, sigue funcionando sin cambios si no
  se migra de inmediato.

### 3.10 UI: `me` / `them` en la tira LCD y el drawer

- **Tira LCD** (`App.tsx:675-748`, `lcd-tx-bar`): sin espacio para texto nuevo; se
  reutiliza el patrón de las píldoras de idioma (`lang-pill`, `App.tsx:1002-1015`) para
  mostrar, durante la transcripción con atribución activa, un indicador de pasada
  (`● 1/2` o similar) en el hueco donde hoy vive el porcentaje — no se añade ancho.
- **Drawer de transcripción** (`App.tsx:1024-1038`, `.t-line`): cada línea gana una
  clase `speaker-me` / `speaker-them` / (ninguna si `speaker` es `null`) y un prefijo
  corto de una letra en vez de texto (`M` / `T`) delante de `.ts`, coloreado con las
  variables LCD existentes (una ya usada — `--lcd-fg`— para `me`, y una variante más
  tenue para `them`, sin introducir paletas nuevas). Esto no cambia el ancho de columna
  de `.t-line` porque el prefijo ocupa el mismo espacio que hoy ocupa el índice
  numérico en el fallback de `.txt` (`App.tsx:1043-1044`, `String(i+1).padStart(2,"0")`).
  No se toca `App.css` en tamaño de drawer ni en el ancho de ventana (`WINDOW_OPEN`,
  `App.tsx:89`, ya 472×700 cuando el drawer está abierto).

**Alternativa descartada — burbujas de chat estilo iMessage:** más legible visualmente
pero requiere mucho más alto por línea (padding vertical, alineación L/R) en una
ventana que ya es angosta (472 px de ancho); rompe la estética "LCD monoespaciada" que
domina el resto de la UI. Se descarta.

## 4. Cambios por fichero

- **`src-tauri/src/lib.rs`**
  - `start_recording`: `WavSpec.channels` 1→2 (`lib.rs:168-173`).
  - (Opcional, ver 3.4) `TARGET_SAMPLE_RATE` 48_000→24_000 (`lib.rs:35`), y
    `AEC_FRAME_SIZE` recalculado a "10 ms a la nueva tasa" (`lib.rs:50`).
  - `write_mixed_samples` (`lib.rs:590`) renombrado (p. ej. `write_stereo_samples`) para
    reflejar que ya no mezcla; escribe dos `write_sample` por muestra en vez de una.
    Misma lógica de relleno con `0.0` ante déficit del deque de sistema (ya existe,
    `lib.rs:646`).
  - `SYS_ENABLED` / `MIC_ENABLED`: sin cambio de nombre ni de semántica, solo se aplican
    por canal en vez de en la suma.
- **`src-tauri/src/whisper.rs`**
  - Nueva `ChannelSel` enum + `read_wav_as_channel_16k_f32` (ver 3.5);
    `read_wav_as_mono_16k_f32` pasa a ser un wrapper de compatibilidad.
  - `transcribe` (`whisper.rs:284`) gana lógica de dos pasadas (o una en modo rápido /
    legacy), el merge de 3.8, y los campos nuevos de eventos (3.9).
  - `TranscriptSegment` (`whisper.rs:82-88`), `TranscriptStarted` (`whisper.rs:112-117`),
    `TranscriptDone` (`whisper.rs:91-95`): campos nuevos descritos en 3.9 y 5.2.
- **`src-tauri/src/lib.rs`** (comando): `transcribe_recording` (`lib.rs:361-380`) gana
  parámetro `attribute_speakers: Option<bool>` (ver 5.1).
- **`src/App.tsx`**
  - Tipos `TranscriptSegment`, `TranscriptStarted`, `TranscriptDone` (`App.tsx:35-47`)
    con los campos nuevos.
  - Render de `.t-line` (`App.tsx:1024-1038`) con clase/prefijo de hablante (3.10).
  - Toggle "atribuir hablante" junto a los `lang-pill` (`App.tsx:1002-1015`).
- **`src-tauri/src/system_audio.rs`**: sin cambios funcionales; si se aplica el cambio
  de tasa de 3.4, `SCStreamConfiguration::with_sample_rate` (`system_audio.rs:53`) debe
  usar la nueva constante (ya la recibe como parámetro `sample_rate`, así que no hace
  falta tocar este fichero si `TARGET_SAMPLE_RATE` cambia en su único punto de origen).

## 5. Contratos

### 5.1 Comando `transcribe_recording`

```rust
#[tauri::command]
async fn transcribe_recording(
    app: AppHandle,
    path: String,
    model: Option<String>,
    language: Option<String>,
    attribute_speakers: Option<bool>, // nuevo; default: true si el WAV es estéreo
) -> Result<whisper::TranscriptResult, String>
```

Comportamiento: si `attribute_speakers` es `Some(false)` o el WAV tiene 1 canal, se
transcribe solo la mezcla (`pass: "mixed"`, `speaker: null` en todos los segmentos). Si
es estéreo y `true` (o `None`, tratado como `true` por defecto), dos pasadas L/R + merge.

### 5.2 Eventos (payload ampliado, snake_case en JSON — igual convención que hoy)

```rust
#[derive(Serialize, Clone)]
pub struct TranscriptSegment {
    pub path: String,
    pub index: usize,           // índice final, post-merge
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub speaker: Option<&'static str>, // "me" | "them" | None
}

#[derive(Serialize, Clone)]
pub struct TranscriptStarted {
    pub path: String,
    pub model: String,
    pub language: String,
    pub audio_seconds: f64,
    pub pass: &'static str,     // "left" | "right" | "mixed"
}

#[derive(Serialize, Clone)]
pub struct TranscriptDone {
    pub path: String,
    pub language: String,
    pub segment_count: usize,
    pub pass: &'static str,
    pub is_final: bool,         // true solo en el evento tras el merge completo
}
```

`TranscriptResult` (`whisper.rs:97-103`, valor de retorno del comando, no evento) gana
`segments: Vec<TranscriptSegment>` ya fusionados — hoy solo devuelve `text` plano; esto
es lo que consume el plan 02 para construir el sidecar.

## 6. Migración / compatibilidad

- WAVs mono existentes: `spec.channels == 1` ⇒ una sola pasada `Mixed`, `speaker: null`
  en todos los segmentos, `pass: "mixed"`. Ningún cambio de comportamiento visible salvo
  los campos nuevos (que el frontend actual ignora si no se actualiza a la vez).
- Grabaciones nuevas con `attribute_speakers: false`: WAV estéreo en disco pero
  transcrito como mezcla — el sidecar (plan 02) debe reflejar `channels: {mic: true,
  system: true}` (hubo dos canales grabados) aunque `speaker` sea `null` en todos los
  segmentos (no se atribuyó). Son ejes independientes.
- Si el cambio de `TARGET_SAMPLE_RATE` a 24 kHz se aplica, es una migración de
  comportamiento de grabación, no de lectura: los WAV de 48 kHz ya existentes se siguen
  leyendo igual (el resampler de whisper ya soporta ratios arbitrarios).

## 7. Plan de verificación

Sin tests automatizados en el repo (`00-CONTEXT.md`); verificación manual:

1. Grabar ~30 s hablando por el mic mientras se reproduce audio de sistema (p. ej. un
   vídeo) → abrir el `.wav` resultante en un reproductor/QuickLook y confirmar
   visualmente en un editor de forma de onda (o `afinfo`) que es estéreo, 2 canales.
2. `afinfo rek-....wav` para confirmar `channels: 2`, sample rate esperada.
3. Desactivar el gate de sistema (`set_mix_gates(mic, false)`) durante una grabación y
   confirmar que el canal R queda en silencio total (RMS≈0) al analizar el WAV, y que el
   canal L sigue con señal.
4. Forzar fallo de `SystemAudioCapture::start` (revocar permiso de Screen Recording) y
   confirmar que la grabación no crashea y el canal R queda en silencio toda la toma.
5. Transcribir la grabación del paso 1 con `attribute_speakers: true` y comprobar en la
   UI que aparecen líneas etiquetadas `me` y `them` intercaladas por tiempo, y que el
   orden final coincide con lo dicho realmente (hablar por turnos claros para facilitar
   la verificación).
6. Repetir con una grabación donde mic y sistema se solapen deliberadamente (hablar
   mientras el vídeo también tiene voz) y confirmar que aparecen dos segmentos
   consecutivos con timestamps superpuestos, sin texto fusionado ni perdido.
7. Transcribir un `.wav` mono antiguo (de antes de este cambio) y confirmar que no
   rompe: una sola pasada, todos los `speaker: null`.
8. Medir el tiempo total de transcripción con atribución activa vs. modo rápido en el
   mismo fichero, para documentar el coste real en la UI/README si procede.

## 8. Riesgos y estimación

- **Riesgo alto**: reordenamiento de `TARGET_SAMPLE_RATE` (3.4) tiene radio de impacto
  amplio (AEC, ScreenCaptureKit, resampler) y puede introducir regresiones sutiles de
  calidad de audio o de cancelación de eco que solo se notan al oído. Se recomienda
  tratarlo como sub-tarea separada y probada de forma aislada antes de fusionar con el
  resto de este plan; el resto del plan funciona igual a 48 kHz.
- **Riesgo medio**: el comportamiento del backend Metal de whisper-rs ante pasadas
  secuenciales rápidas (crear/destruir `state` dos veces por transcripción) no está
  perfilado; si hay una regresión de rendimiento notable habrá que medir si conviene
  reusar un único `state` para ambas pasadas (llamando `full()` dos veces sobre el mismo
  `state`, si whisper-rs lo permite) en vez de crear dos.
  el frontend a la vez que llegan es el compromiso descrito en 3.9; si distrae más de lo
  que ayuda, se puede optar por no mostrar nada de la pasada L hasta que ambas terminen.
- **Riesgo bajo**: el prefijo de una letra (`M`/`T`) en `.t-line` puede no ser
  suficientemente legible a las fuentes pequeñas de la estética LCD; validar con
  captura de pantalla real antes de cerrar el diseño visual.
- **Estimación**: **M** (estéreo + gates + merge + eventos + UI mínima), sin contar el
  cambio de sample rate. Con el cambio de sample rate incluido: **L**.
