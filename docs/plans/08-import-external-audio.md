# 08 — Importar audio/vídeo externo

> **Estado: implementado.** `src-tauri/src/import.rs` (nuevo), `import_recording` en
> `lib.rs`, botón "IMPORT…" + drag&drop en `App.tsx`. Decisión de decoder confirmada:
> opción C (AVFoundation/`AVAssetReader`), sin reducir alcance — la extracción `unsafe`
> del `AudioBufferList` se implementó y se validó con un harness aparte (fuera del
> repo) contra ficheros AIFF, M4A/AAC, MP3, MP4 con vídeo+audio y `.mov` solo-vídeo
> reales, antes de escribir el código de producción. 13 tests unitarios nuevos
> (`import.rs` + `whisper.rs`), 131 tests totales en verde. Pendiente verificación
> manual: los pasos 1-2 y 7-8 de §7 (ficheros reales del usuario, ventana real).
>
> Desviaciones respecto al plan escrito:
> - **`AVFormatIDKey`/`AVSampleRateKey`/etc. no están en `objc2-av-foundation`** (su
>   `AVAudioSettings.rs` generado está vacío) — el plan no lo anticipó. Se declaran como
>   `extern "C" { static X: &'static NSString; }` en `import.rs`, resueltos en link-time
>   vía el framework `AVFoundation` ya enlazado (que reexporta `AVFAudio`, donde viven).
>   Confirmado con un test de enlace aparte antes de asumirlo.
> - **Orden de validación de errores distinto al de la tabla §3.7**: se prueba
>   `AVAssetReader::assetReaderWithAsset_error` *antes* de mirar las pistas de audio
>   (no `AVAsset.isReadable`, que es un bool sin motivo) — da un `NSError` real y
>   cubre igual el caso "vídeo sin pista de audio" a continuación.
> - **El campo `channels: {mic:false, system:false}` del sidecar es informativo, no
>   funcional**: la atribución de hablante (`whisper::transcribe`) decide por el nº de
>   canales real del WAV (`wav_channels`), nunca por este campo — como el propio wav
>   importado siempre se escribe mono, ese camino de código ni se activa. Se mantiene el
>   campo igual porque no cuesta nada y documenta la intención.
> - **`whisper::TranscriptDoc` gana dos campos** (`source`, `import: Option<ImportInfo>`)
>   con `#[serde(default)]`, y `transcribe()` los carry-overea igual que `marks`/`summary`
>   — el plan avisaba de este riesgo de coordinación con el plan 02 (§6/§8); como el 02
>   ya estaba implementado al llegar a este plan, el propio módulo 08 hizo el cambio.

> Depende del contrato compartido en `00-CONTEXT.md`. Cruza con el plan `01`
> (convención L=mic/R=system) y con el plan `02` (dueño del esquema `.json`), ninguno
> de los cuales existe todavía como fichero en `docs/plans/` en el momento de escribir
> esto — se referencian por lo que `00-CONTEXT.md` ya fija como contrato.

## 1. Objetivo

Permitir arrastrar o seleccionar un fichero de audio/vídeo que Rekk no ha grabado
(`.m4a`, `.mp3`, `.wav`, `.aac`, `.mp4`, `.mov`) y transcribirlo con el mismo pipeline
local, sin salir del silo actual de "solo lo que yo grabé".

## 2. Estado actual — qué existe y qué falta

- **Decodificación**: `read_wav_as_mono_16k_f32` (`whisper.rs:424-490`) solo abre WAV
  vía `hound::WavReader`. No hay decoder de MP3/AAC/MP4 en el repo. `hound::WavReader::open`
  fallará con cualquier contenedor que no sea RIFF/WAVE — no hay ruta de import hoy.
- **Downmix**: ya existe y es correcto para el caso genérico — `whisper.rs:453-459`
  promedia N canales sin distinguir semántica. El riesgo NO es que falte downmix, es que
  un futuro consumidor (plan 01, que introduce `channels: {mic, system}` con semántica
  L=mic/R=system para separar hablantes) podría interpretar el L/R de un fichero
  **importado** como mic/system y partirlo en dos hablantes falsos. Hoy esa lógica de
  split-por-canal no existe todavía, así que no hay bug que corregir en código — hay que
  **prevenir que se cree** cuando se escriba, fijando aquí el contrato de qué campo del
  sidecar debe consultar antes de intentar ese split.
- **Resampler genérico**: `whisper.rs:478-490`, interpolación lineal sin filtro
  antialiasing, solo se activa si el ratio de sample rate no es exactamente 3.0 (48k→16k).
  Con WAV a 48 kHz nunca se ejecuta hoy. Cualquier fichero importado a otra frecuencia
  (44.1 kHz típico de MP3/M4A) lo activaría si se le pasara tal cual.
- **`list_recordings`** (`lib.rs:785-833`) escanea `recording_dir()` y **filtra
  `extension == "wav"` a piñón** (`lib.rs:791`) — cualquier otro formato es invisible
  hoy. La duración se deriva leyendo la cabecera WAV con `hound` (`lib.rs:809-820`), no
  desde el sidecar.
- **`delete_recording`/`reveal_recording`** (`lib.rs:857-889`) exigen
  `path.starts_with(recording_dir())` — es una guarda de seguridad deliberada que impide
  actuar sobre ficheros fuera de la carpeta de Rekk.
- **Sandbox**: `Entitlements.plist` solo declara `com.apple.security.device.audio-input`.
  **No hay `com.apple.security.app-sandbox`** — la app no está sandboxed. Esto invalida
  cualquier preocupación sobre security-scoped bookmarks para referenciar ficheros
  externos; el proceso puede leer cualquier ruta a la que el usuario de macOS tenga
  acceso, sin fricción de permisos adicional.
- **Sin reproductor de audio**: no hay `<audio>` ni nada equivalente en `App.tsx` — Rekk
  hoy no permite escuchar una grabación, solo transcribirla y leer el texto. Esto es
  relevante para la decisión de copiar/convertir: no hay una demanda actual de conservar
  el fichero original en su calidad nativa "por si el usuario quiere reproducirlo".
- **Dependencias objc2 ya en `Cargo.toml`** (`src-tauri/Cargo.toml:34-35`):
  `objc2 = "0.6"` y `objc2-av-foundation = "0.3.2"` con features
  `["AVCaptureDevice", "AVMediaFormat", "block2"]` **únicamente**. Ninguna de las clases
  necesarias para leer un asset (`AVAsset`, `AVAssetTrack`, `AVAssetReader`,
  `AVAssetReaderTrackOutput`) está en el feature-set activado hoy — hará falta
  ampliarlo. Comprobado contra `Cargo.lock`: **`objc2-core-media` no está ni siquiera
  como dependencia transitiva** (grep sobre `Cargo.lock` no la encuentra). Sí está ya
  vendida transitivamente `objc2-core-audio-types` (0.3.2) y `objc2-audio-toolbox`
  (0.3.2), útiles para interpretar el `AudioBufferList` de una `CMSampleBuffer`.
- **No hay comando de import ni plugin de diálogo/drag&drop instalado.** `tauri-plugin-dialog`
  no está en `Cargo.toml` ni en `package.json`.

## 3. Diseño

### 3.1 Decodificación — la decisión central

Tres opciones evaluadas en serio:

**A. `symphonia` (Rust puro).**
Pros: sin FFI, sin `unsafe`, comunidad activa, cobertura sólida de MP3/FLAC/OGG/WAV.
Contras que la descartan para este caso concreto:
- **No decodifica contenedores `.mp4`/`.mov` de vídeo.** El demuxer `isomp4` de
  symphonia está pensado para audio-en-MP4 (M4A), no para pistas de vídeo QuickTime
  con audio embebido (grabaciones de Zoom en `.mov`, capturas de pantalla con audio).
  El propio encargo pide explícitamente soportar `.mp4`/`.mov` — symphonia no cubre ese
  requisito de forma fiable, es un fallo duro, no un matiz.
- El soporte de AAC (LC/HE) ha sido históricamente el más joven del proyecto; hay
  riesgo real de fallar con ficheros AAC "normales" (notas de voz de iPhone son AAC-LC
  dentro de `.m4a`, deberían ir bien, pero no hay garantía documentada para todos los
  perfiles que puede producir Zoom/apps de terceros).
  y **no incluye un resampler** — para llevar 44.1 kHz → 16 kHz con calidad decente
  habría que sumar `rubato` como dependencia adicional, con su propio coste de
  compilación.
- Coste de compilación: no es descomunal (es Rust puro, no C), pero añade varios
  crates al grafo de build (core + demuxers + decoders de mp3/aac/isomp4) sobre un
  proyecto que ya tarda 2-4 min compilando whisper.cpp/webrtc. No es el argumento
  decisivo, pero suma en la dirección equivocada.

**B. `afconvert`/`ffmpeg` como proceso externo.**
Descartada. `afconvert` viene con macOS (no hay que embeber nada), pero: (1) es una
herramienta de línea de comandos no documentada por Apple como API estable — sus flags
pueden cambiar entre versiones de macOS sin aviso; (2) no da progreso streameable fácil
de parsear (habría que forzar un fichero temporal intermedio igual que con AVFoundation,
pero con peor observabilidad de errores — solo stderr de texto libre en vez de
`NSError.localizedDescription`); (3) invocar un proceso externo desde una app de
escritorio para algo que el propio framework del sistema resuelve en proceso es una
complejidad añadida sin beneficio, dado que no hay sandbox que lo justifique. `ffmpeg`
bundleado se descarta directamente: dispara el tamaño del binario y complica licencias
(LGPL con builds que incluyen códecs no libres) para un problema que macOS ya resuelve
nativo.

**C. AVFoundation / `AVAssetReader` vía `objc2` — recomendada.**
La app es macOS-only (`#[cfg(target_os = "macos")]` en todo lo que toca captura/whisper,
`minimumSystemVersion: "11.0"` en `tauri.conf.json`), así que la portabilidad de
symphonia no aporta nada real. AVFoundation da:
- Cobertura total y gratuita de `.m4a`/`.mp3`/`.aac`/`.mp4`/`.mov` — es literalmente el
  decoder que usa QuickTime Player, no hay hueco de formato.
- **`AVAssetReaderTrackOutput.outputSettings` puede pedir directamente PCM a la
  frecuencia y nº de canales que queramos** (`AVSampleRateKey`, `AVNumberOfChannelsKey`,
  `AVLinearPCMIsFloatKey`, etc.). Esto significa que el downmix estéreo→mono y el
  resample a la frecuencia destino los hace el `AudioConverter` de Apple **durante la
  decodificación**, con anti-aliasing correcto — resuelve de un solo golpe los dos
  problemas que el encargo pide evaluar por separado (downmix ad-hoc y resampler sin
  filtro), sin escribir ni un resampler propio ni añadir `rubato`.
- Coste de binario/compilación: cero. `AVFoundation`/`CoreMedia`/`AudioToolbox` son
  frameworks de sistema ya enlazados (la app ya usa AVFoundation para
  `AVCaptureDevice`). Los crates `objc2-*` son solo declaraciones FFI (`extern "C"` +
  metadatos de Objective-C), no generan código pesado — añadir `objc2-core-media` no
  se nota en el tiempo de build.
- Contras reales, no hay que ocultarlos: (1) hace falta escribir `unsafe` para extraer
  el `AudioBufferList` de cada `CMSampleBuffer` (vía
  `CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer`) — es la parte de más
  complejidad de implementación de todo el plan; (2) las APIs síncronas de `AVAsset`
  (`tracksWithMediaType:`) están marcadas *deprecated* desde macOS 13 en favor de
  `load(.tracks)` asíncrono — siguen funcionando para ficheros locales, pero conviene
  aislarlas detrás de una función propia para no repetir el patrón por todo el código.

**Decisión: opción C.** Requiere ampliar features de `objc2-av-foundation`
(`AVAsset`, `AVAssetTrack`, `AVAssetReader`, `AVAssetReaderOutput`) y añadir
`objc2-core-media` (nueva dependencia directa, no está ni transitivamente) para
`CMSampleBuffer`/`CMTime`. `objc2-core-audio-types` ya está disponible transitivamente
para el layout del `AudioBufferList`.

### 3.2 Formato de salida del decoder y por qué mata dos problemas del encargo a la vez

Se le pide al `AVAssetReaderTrackOutput` PCM **mono, `Int16`, 48 kHz** — exactamente el
`hound::WavSpec` que ya usa el grabador nativo (`lib.rs:168-172`,
`TARGET_SAMPLE_RATE = 48_000` en `lib.rs:35`). Consecuencias:

- El downmix (estéreo, 5.1, lo que sea) lo hace el `AudioConverter` de Apple al pedir
  `AVNumberOfChannelsKey: 1`, no un promedio ingenuo por nuestra parte y, sobre todo,
  **nunca se interpreta el L/R del fichero importado como mic/system** — nunca llega
  a existir un array de 2 canales en nuestro código para ese caso, así que no hay forma
  de que la lógica del plan 01 (que actuará sobre `channels.mic`/`channels.system`) lo
  confunda con una grabación propia. Se refuerza además con el campo de sidecar nuevo
  descrito en 3.4.
- El resample a la frecuencia final lo hace el mismo `AudioConverter`, con
  anti-aliasing correcto, así que **no hace falta tocar ni mejorar el resampler lineal
  de `whisper.rs:478-490`** ni añadir `rubato`. Al escribir siempre a 48 kHz mono, el
  fichero resultante golpea la rama `ratio == 3.0` de `read_wav_as_mono_16k_f32`
  (boxcar 3:1, ya existente) — el import reutiliza el pipeline de transcripción **sin
  ningún cambio** en `whisper.rs`.

Alternativa descartada: decodificar directamente a 16 kHz mono y guardar ese WAV
reducido. Se descarta porque (a) no hay reproductor en la app hoy, pero no hay que
cerrar la puerta a que lo haya — 48 kHz conserva más margen; (b) al igualar el
`WavSpec` exacto del grabador, **cero ramas nuevas** en `read_wav_as_mono_16k_f32`,
`list_recordings`, `delete_recording`, `reveal_recording`; con 16 kHz habría que estar
seguro de que ninguna de esas funciones asume 48 kHz en algún sitio no evidente. El
coste en disco de 48 kHz/16-bit/mono es el mismo que ya asumen las grabaciones propias
de Rekk (no es un caso nuevo de "ficheros grandes" distinto al que ya existe).

### 3.3 Copiar vs convertir vs referenciar in-situ — decisión de diseño central

**Opción 1 — copiar el fichero original tal cual a `recording_dir()`.**
Descartada: para un `.mp4` de una reunión de 2h, copiar el contenedor completo
duplica también la pista de vídeo solo para quedarnos con el audio — desperdicio de
disco potencialmente de gigabytes. Además no resuelve nada: seguiría haciendo falta
decodificar en cada `transcribe_recording`, y `list_recordings` seguiría sin poder
listarlo (filtro `== "wav"`, `lib.rs:791`) sin tocarlo.

**Opción 2 — referenciar in-situ (guardar solo la ruta absoluta).**
Descartada, con más detalle porque es la más tentadora y la que más rompe supuestos
del contexto:
- `list_recordings` hoy descubre grabaciones **escaneando un directorio**
  (`lib.rs:785-833`). Un fichero externo en `~/Downloads` no aparece por ese escaneo;
  haría falta un índice/manifiesto persistente (p. ej. `imports.json` en
  `recording_dir()`) que recuerde qué rutas externas están "importadas". Eso es, de
  facto, la mini base de datos que `00-CONTEXT.md` dice explícitamente que el proyecto
  no tiene ("Sin base de datos. El estado vive en el filesystem") — no es ilegal, pero
  es una desviación real del patrón actual que hay que justificar, y aquí no compensa.
- `delete_recording` (`lib.rs:875-889`) pasaría a tener dos semánticas distintas bajo
  el mismo botón: para una grabación propia, "borrar" es literal; para una referencia
  externa, "borrar" **no puede** significar `fs::remove_file` sobre el original del
  usuario (borrarle su nota de voz de WhatsApp sin que lo pida explícitamente es
  inaceptable) — tendría que significar "quitar de la lista de Rekk", una acción
  distinta que necesita su propia copia de UI/confirmación en una ventana de 472×240
  que ya está apretada.
- La guarda de seguridad `path.starts_with(recording_dir())` (`lib.rs:860`, `878`)
  existe para impedir que el frontend pida revelar/borrar cualquier ruta del sistema.
  Referenciar in-situ obliga a sustituir esa guarda por "¿está en el manifiesto de
  imports conocidos?" — viable, pero es superficie de seguridad nueva a mantener.
- Sin sandbox (ver 2), no hay problema de *bookmarks* de seguridad para leer el
  fichero — pero eso no arregla los tres puntos anteriores, que son de arquitectura,
  no de permisos.

**Opción 3 — convertir a WAV 48 kHz mono y guardar la copia convertida en
`recording_dir()`. El original del usuario no se toca nunca — Rekk solo se queda con
una copia transcodificada, propia, exactamente como si la hubiera grabado él.**
**Decisión.** Es la que menos invariantes rompe:
- `list_recordings`, `delete_recording`, `reveal_recording`,
  `read_wav_as_mono_16k_f32` siguen operando exclusivamente sobre WAVs dentro de
  `recording_dir()` — **cero cambios estructurales** en esas cuatro funciones. El
  único cambio en `list_recordings` es leer el sidecar (si existe) para exponer un
  flag `is_imported`/`original_name` — aditivo, no estructural.
  "Borrar" vuelve a significar una sola cosa siempre: borra la copia de Rekk, nunca el
  original del usuario, porque el original nunca estuvo en `recording_dir()`.
- Coste en disco: el mismo orden de magnitud que ya asumen las grabaciones propias
  (48 kHz/16-bit/mono ≈ 96 KB/s ≈ 345 MB/hora), **no un caso nuevo** de "ficheros
  grandes" — de hecho suele ser *menor* que copiar el contenedor de vídeo original.
  Se pierde el contenedor/códec original (el usuario conserva su fichero intacto donde
  estaba; Rekk solo pierde su copia si el usuario borra la importada desde Rekk).
- Se aplica siempre, incluso si el fichero de entrada ya es un WAV mono 48 kHz: un
  único camino de código (decodificar vía `AVAssetReader` → volver a escribir con
  `hound`) en vez de un passthrough especial para WAV — menos ramas, y garantiza que
  ningún WAV estéreo importado se cuele en el pipeline con 2 canales.

### 3.4 Extensión del sidecar — aditiva, sin romper el contrato

`00-CONTEXT.md` fija que el plan `02` es dueño del esquema y que nadie puede renombrar
ni eliminar los campos fijados. Este plan **propone una extensión aditiva** que el
plan `02` debe incorporar cuando escriba el sidecar por primera vez (hoy `transcribe()`
en `whisper.rs:284-418` **no escribe ningún `.json`**, solo el `.txt` — el sidecar es
enteramente responsabilidad del plan `02`, todavía no implementado). Como el import
sucede **antes** de que exista transcripción, el comando de import de este plan es
quien crea el sidecar por primera vez con los campos que conoce; cuando el plan `02`
implemente la escritura del sidecar en `transcribe()`, **debe leer-modificar-escribir**
(merge) en vez de sobreescribir, o se perderán los campos de import. Se marca como
riesgo de coordinación en la sección 8.

Campos nuevos propuestos (todos opcionales / con default retrocompatible):

```jsonc
{
  // ...campos existentes del contrato sin tocar...
  "channels": { "mic": false, "system": false },   // import: nunca true
  "source": "imported",                             // nuevo. "recorded" si se omite
  "import": {                                        // nuevo. null si no es import
    "original_name": "Nota de voz.m4a",
    "original_path": "/Users/dbr/Downloads/Nota de voz.m4a", // informativo, puede caducar
    "original_format": "m4a",
    "imported_at": "2026-08-11T10:30:00Z"
  }
}
```

`channels.mic`/`channels.system` en `false, false` (nunca `true`) es la señal explícita
que cualquier lógica futura de split-por-canal (plan 01) debe consultar antes de tratar
un fichero como grabación propia con dos hablantes. `speaker` en cada segmento sigue
siendo `null`, ya cubierto por el contrato existente.

### 3.5 Ficheros grandes y no bloquear la UI

Mismo patrón que `transcribe_recording` (`lib.rs:359-382`): el comando de import es
`async fn` en el runtime de Tauri, pero el trabajo de decodificación (llamadas
Objective-C/CoreMedia síncronas y bloqueantes) se ejecuta dentro de
`tauri::async_runtime::spawn_blocking`. Progreso: `AVAsset.duration` (vía `CMTime`,
convertible con `CMTimeGetSeconds`) da el total antes de empezar a leer; cada
`CMSampleBuffer` devuelto por `copyNextSampleBuffer()` lleva su
`presentationTimeStamp`, así que `percent = pts / duration * 100` se puede emitir con
el mismo throttle que ya usa `set_progress_callback_safe` en `whisper.rs:365-387`
(máx. cada 80 ms). Se define un nuevo grupo de eventos (`import-*`, ver 5.2) en vez de
reutilizar `transcript-*` literalmente, porque decodificar un import es una fase
distinta y anterior a transcribir — el fichero WAV resultante de un import pasa después
por el flujo de `transcribe_recording` **sin cambios**, y ahí sí se emiten los
`transcript-*` existentes tal cual.

### 3.6 Selección de fichero: dialog + drag&drop

- **Drag & drop**: Tauri v2 lo da de serie a nivel de webview (`dragDropEnabled` en la
  config de ventana, activo por defecto — no está desactivado en
  `tauri.conf.json:11-21`), expuesto en JS vía
  `getCurrentWebview().onDragDropEvent(cb)` de `@tauri-apps/api/webview`. **No requiere
  plugin ni entrada en `capabilities/default.json`** — es un evento nativo del webview,
  no una invocación IPC sujeta al sistema de permisos de Tauri. Verificar en
  implementación que no colisiona con algún `onDrop`/`preventDefault` HTML ya existente
  (no se ha encontrado ninguno en `App.tsx` con el grep actual).
- **Diálogo "Importar archivo…"**: `tauri-plugin-dialog` **no está instalado** (no
  aparece en `Cargo.toml` ni en `package.json`). Los tres pasos exigidos por
  `00-CONTEXT.md`:
  1. `Cargo.toml`: añadir `tauri-plugin-dialog = "2"` a `[dependencies]` y
     `.plugin(tauri_plugin_dialog::init())` en el builder de `run()` (`lib.rs`, cerca
     de donde ya se registra `tauri_plugin_opener::init()`).
  2. `package.json`: añadir `@tauri-apps/plugin-dialog` (`^2`).
  3. `src-tauri/capabilities/default.json`: añadir el permiso (`dialog:default` o el
     más granular `dialog:allow-open`) al array `permissions`.
- Filtro de extensiones del diálogo: `m4a`, `mp3`, `wav`, `aac`, `mp4`, `mov`.

### 3.7 Validación

Sin `unwrap`, mensajes concretos:

| Caso | Dónde se detecta | Mensaje |
|---|---|---|
| 0 bytes | `fs::metadata` antes de tocar AVFoundation | "El fichero está vacío." |
| Formato no reconocido / corrupto | `AVAssetReader::new` devuelve error, o `startReading()` es `false` | "No se pudo leer el fichero: formato no soportado o corrupto (`<NSError.localizedDescription>`)." |
| Vídeo sin pista de audio | `tracks(withMediaType: .audio)` vacío | "Este fichero no contiene audio." |
| Fallo a mitad de lectura (`copyNextSampleBuffer` devuelve `nil` con `status == .failed`) | dentro del bucle de decode | "Error al decodificar el audio: `<reader.error>`." |
| DRM / contenido protegido | mismo camino que "corrupto", `NSError` lo indica en su descripción | se propaga el texto de Apple tal cual, sin caso especial |

## 4. Cambios por fichero

- **`src-tauri/Cargo.toml`**
  - Ampliar features de `objc2-av-foundation`: añadir `AVAsset`, `AVAssetTrack`,
    `AVAssetReader`, `AVAssetReaderOutput` (nombres exactos de feature a confirmar
    contra el `Cargo.toml` publicado de la crate en el momento de implementar).
  - Añadir `objc2-core-media` (nueva, para `CMSampleBuffer`/`CMTime`).
  - Añadir `tauri-plugin-dialog = "2"`.
- **`src-tauri/src/import.rs` (nuevo módulo)**
  - `pub fn decode_to_wav(app: &AppHandle, source: &Path, dest: &Path) -> Result<ImportMeta, String>`:
    abre el asset, valida pista de audio, construye `AVAssetReaderTrackOutput` con
    `outputSettings` a 48 kHz/mono/Int16, bucle de `copyNextSampleBuffer`, emite
    `import-progress`, escribe el WAV de salida con `hound::WavSpec` idéntico al del
    grabador (`lib.rs:168-172`).
  - `struct ImportMeta { original_name: String, original_path: String, original_format: String, duration_ms: u64 }`.
  - Extracción `unsafe` del `AudioBufferList` desde `CMSampleBuffer` — aislada en una
    función propia y comentada, es la pieza de mayor riesgo de implementación.
- **`src-tauri/src/lib.rs`**
  - Nuevo comando `import_recording(app: AppHandle, source_path: String) -> Result<RecordingEntry, String>`
    (mismo patrón `async fn` + `spawn_blocking` que `transcribe_recording`,
    `lib.rs:359-382`): valida, genera nombre destino en `recording_dir()`
    (`rekk-import-<timestamp>.wav`, para evitar colisiones y caracteres raros del
    nombre original), llama a `import::decode_to_wav`, escribe el sidecar inicial
    (3.4), devuelve la `RecordingEntry` resultante.
  - `struct RecordingEntry` (`lib.rs:774-782`): añadir `is_imported: bool` y
    `original_name: Option<String>` — aditivo, no rompe a los consumidores actuales.
  - `list_recordings` (`lib.rs:785-833`): al construir cada `RecordingEntry`, leer el
    sidecar (`with_extension("json")`) si existe y poblar los dos campos nuevos; si no
    hay sidecar, `is_imported: false`, `original_name: None` (grabación propia o
    legacy). **No se toca el filtro `extension == "wav"`** (3.3 explica por qué no
    hace falta) ni la lógica de duración (`lib.rs:809-820`, sigue leyendo la cabecera
    WAV, correcta también para imports porque ya son WAV de verdad).
  - Registrar `import_recording` en el `invoke_handler` de `run()`.
  - Registrar `.plugin(tauri_plugin_dialog::init())` en el builder.
- **`src-tauri/capabilities/default.json`**: añadir permiso de `dialog`.
- **`package.json`**: añadir `@tauri-apps/plugin-dialog`.
- **`src/App.tsx`**
  - Extender el tipo `RecordingEntry` (`App.tsx:52-59`) con `is_imported: boolean` y
    `original_name: string | null`.
  - Listener de drag&drop sobre la ventana (vía `getCurrentWebview().onDragDropEvent`)
    que, si `drawer !== "closed"` o incluso siempre, llama a `import_recording` por
    cada ruta soltada con extensión reconocida y añade un toast de progreso/errores
    (reusa el sistema de `toasts` ya existente, `App.tsx:106-108`).
  - Botón "Importar…" en la cabecera del drawer de ficheros (`App.tsx:801-808`, junto
    a `files-head`) que invoca `open()` del plugin `dialog` y luego `import_recording`.
  - En el render de cada fila (`App.tsx:827-845`): si `f.is_imported`, mostrar
    `f.original_name ?? f.name` en vez de `f.name`, y aplicar una clase `imported` a la
    fila para el marcador visual (3.8).
- **`src/App.css`**
  - `.file-row.imported .name::before { content: "⇩ "; }` (o glifo equivalente),
    sustituyendo el `►` de `App.css:785-789` solo para filas importadas — cero
    elementos nuevos de layout, respeta el grid `70px 1fr 60px 26px` de
    `App.css:749-751`.

## 5. Contratos

### 5.1 Comando Tauri nuevo

```
import_recording(source_path: string) -> RecordingEntry
```
Errores: fichero vacío, formato no soportado/corrupto, sin pista de audio, error de
escritura en disco — todos como `Err(String)` legible, nunca panic.

### 5.2 Eventos nuevos (Rust → JS), estilo `transcript-*`

| Evento | Payload | Cuándo |
|---|---|---|
| `import-started` | `{ source_path, original_name }` | al empezar a decodificar |
| `import-progress` | `{ source_path, percent }` | cada ≥80ms durante el bucle de `copyNextSampleBuffer` |
| `import-done` | `{ source_path, path, duration_ms }` | WAV escrito y sidecar creado; `path` es la ruta final en `recording_dir()` |
| `import-failed` | `{ source_path, message }` | cualquier error de 3.7 |

Nombres de campo en snake_case (igual que el resto, sin `rename_all` explícito — hay
que declarar los structs ya en snake_case como el resto de payloads de `whisper.rs`).

### 5.3 Extensión del `RecordingEntry` (comando `list_recordings`, `import_recording`)

```jsonc
{
  "path": "...", "name": "...", "duration_ms": 0, "size_bytes": 0,
  "modified_secs": 0, "has_transcript": false,
  "is_imported": false,        // nuevo
  "original_name": null        // nuevo, string | null
}
```

### 5.4 Extensión del sidecar `.json` — ver 3.4 (propuesta al plan 02)

## 6. Migración / compatibilidad

- Grabaciones propias existentes: `is_imported` siempre `false` al no existir sidecar
  o al existir uno sin el campo `source` — comportamiento por defecto, cero regresión.
- El `.txt` se sigue escribiendo igual para los imports en el momento en que se
  transcriban (vía el `transcribe_recording` existente, sin cambios) — cumple la regla
  del contrato de que el `.txt` nunca desaparece.
- Si el plan `02` llega a implementarse antes que este, su `transcribe()` debe hacer
  merge sobre un sidecar preexistente en vez de sobreescribirlo — dependencia a anotar
  en ese plan cuando se escriba.
- Nada cambia para consumidores que ignoren los campos nuevos de `RecordingEntry` o del
  sidecar — todo aditivo.

## 7. Plan de verificación (manual, no hay tests)

1. Arrastrar un `.m4a` grabado con Voice Memos de iPhone → aparece en el drawer de
   ficheros con el nombre original, `is_imported` visualmente marcado, duración
   correcta.
2. Repetir con un `.mp3` (p. ej. exportado de una app de podcasts) y con un `.mp4`
   de una grabación de Zoom con vídeo — confirmar que el audio se extrae igual y el
   vídeo se ignora.
3. Importar un `.wav` estéreo (p. ej. una nota de voz grabada en estéreo) y comprobar
   con un inspector de audio (`afinfo` sobre el WAV resultante) que el fichero
   guardado es mono 48 kHz, no dos canales.
4. Transcribir el import resultante con el flujo normal (`transcribe_recording`) y
   confirmar que el `.txt` y (cuando exista plan 02) el sidecar tienen `speaker: null`
   en todos los segmentos.
5. Soltar un fichero de 0 bytes y un `.txt` renombrado a `.mp3` → mensajes de error
   concretos en toast, sin crash de la app.
6. Importar un `.mov` sin pista de audio (solo vídeo) → mensaje "no contiene audio".
7. Importar un fichero de ~2h (o simular con uno de 20-30 min) y verificar que la UI
   sigue respondiendo (mover la ventana, abrir el drawer setup) mientras
   `import-progress` avanza.
8. Borrar desde Rekk una grabación importada y confirmar que el fichero original del
   usuario (fuera de `recording_dir()`) sigue intacto en su ubicación.
9. `cargo build` limpio y medir el delta de tiempo de compilación frente al baseline
   documentado en `00-CONTEXT.md` (2-4 min) — debería ser marginal dado que
   `objc2-core-media` es solo bindings.

## 8. Riesgos y estimación

**Riesgos**
- La extracción `unsafe` de PCM desde `CMSampleBuffer`/`AudioBufferList` es la parte
  más delicada del plan; un error de layout de memoria ahí es un crash silencioso o
  datos corruptos, no un `Result::Err` limpio — necesita revisión cuidadosa y pruebas
  con ficheros reales variados, no solo el caso feliz.
- Nombres de features exactos de `objc2-av-foundation` (`AVAsset`, `AVAssetReader`,
  etc.) no se han verificado contra el `Cargo.toml` publicado de la crate en esta
  sesión de planificación — confirmar al implementar, pueden no coincidir 1:1 con los
  nombres de clase Objective-C.
- Coordinación con el plan `02` (todavía no escrito): si se implementa primero y no
  contempla merge de sidecar, los imports perderán sus campos de metadata la primera
  vez que se transcriban. Hay que dejarlo escrito en ese plan cuando se redacte.
- APIs síncronas de `AVAsset` (`tracksWithMediaType:`) deprecated desde macOS 13:
  siguen funcionando en macOS 11-15 pero conviene aislarlas para poder migrar a la
  variante `async`/`load(.tracks)` sin tocar el resto del módulo si Apple las retira.
- Ficheros con streams de audio poco comunes (Opus en `.mov`, PCM de 24-bit exótico)
  pueden no tener `outputSettings` de conversión soportados por `AVAssetReader` en
  todas las combinaciones — el mensaje de error de 3.7 cubre el caso, pero no hay
  forma de probarlo exhaustivamente sin una librería de ficheros de prueba variados.

**Estimación**: **L**. El decoder AVFoundation (módulo `import.rs`, con su `unsafe` de
extracción PCM) es el grueso del esfuerzo; el resto (comando, sidecar, dialog plugin,
drag&drop, UI del drawer) es trabajo mecánico ya con patrones existentes que copiar
(`transcribe_recording`, `list_recordings`, sistema de toasts).
