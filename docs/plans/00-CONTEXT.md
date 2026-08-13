# Rekk — Contexto de código para planificación

> Brief compartido por todos los planes de `docs/plans/`. Refleja el estado del repo en
> el commit `623da6f`. Si algo aquí contradice al código, gana el código.

## Stack

- **Tauri v2** (`macos-private-api`), ventana sin decoración, transparente, 472×240.
- **Frontend**: React 19 + TypeScript + Vite 7. Sin router, sin librería de estado,
  sin Tailwind. Todo en `useState` dentro de un único componente.
- **Backend**: Rust 2021. Captura solo macOS (`#[cfg(target_os = "macos")]` en todo lo
  que toque ScreenCaptureKit / AEC / whisper).
- **Sin tests** en el repo (ni Rust ni frontend). No hay CI de tests, solo release.
- **Sin base de datos.** El estado vive en el filesystem.

## Mapa de ficheros

| Fichero | Líneas | Contenido |
|---|---|---|
| `src/App.tsx` | ~1278 | UI completa en un solo componente `App`. Topbar, tira LCD, controles, drawer. |
| `src/App.css` | ~1410 | Estética "LCD handheld". Variables CSS al inicio. |
| `src/main.tsx` | 9 | Bootstrap React. |
| `src-tauri/src/lib.rs` | ~988 | Recorder, comandos Tauri, permisos macOS, listado de ficheros. |
| `src-tauri/src/whisper.rs` | ~491 | Presets de modelos, descarga, caché, inferencia, resampling. |
| `src-tauri/src/system_audio.rs` | ~178 | `SystemAudioCapture` sobre ScreenCaptureKit. |
| `src-tauri/src/main.rs` | 6 | Entry point. |

## Comandos Tauri existentes (`lib.rs`)

```
start_recording -> RecordingStarted      stop_recording -> RecordingStopped
pause_recording                          resume_recording
set_mix_gates(mic, system)               set_aec_enabled(enabled)
transcribe_recording(path, model, lang) -> TranscriptResult
available_models -> Vec<ModelStatus>     download_model(model_id)
cancel_model_download                    setup_status -> SetupStatus
reset_permissions                        restart_app
request_mic_permission                   request_screen_permission
open_privacy_settings(panel)
list_recordings -> Vec<RecordingEntry>   read_transcript(path) -> String
open_recordings_dir                      reveal_recording(path)
delete_recording(path)
```

Todo comando nuevo debe registrarse en el `invoke_handler` de `run()` al final de `lib.rs`.

## Eventos emitidos (Rust → JS)

| Evento | Payload | Origen |
|---|---|---|
| `audio-meter` | `MeterEvent { mic_peak, mic_rms, sys_peak, sys_rms, elapsed_ms, ... }` | `lib.rs:570`, `system_audio.rs:138` |
| `model-download-progress` | `DownloadProgress` | `whisper.rs:240` |
| `transcript-started` | `TranscriptStarted { path, model, language, audio_seconds }` | `whisper.rs:298` |
| `transcript-segment` | `TranscriptSegment { path, index, start, end, text }` | `whisper.rs:355` |
| `transcript-progress` | `TranscriptProgress { path, percent }` | `whisper.rs:380` |
| `transcript-done` | `TranscriptDone { path, language, segment_count }` | `whisper.rs:403` |

Los nombres de campo cruzan a JS en **snake_case** (serde sin `rename_all`); comprobar
cada struct antes de asumir.

## Pipeline de audio actual

1. `start_recording` (`lib.rs:116`) crea un `Processor` de `webrtc-audio-processing`
   a `TARGET_SAMPLE_RATE` (48 kHz) y un `hound::WavWriter` con
   `WavSpec { channels: 1, sample_rate: 48000, bits_per_sample: 16, Int }` (`lib.rs:167`).
2. `SystemAudioCapture::start` alimenta un `SharedSystemAudio`
   (`VecDeque<f32>` + peak/rms) desde ScreenCaptureKit y hace de *render/far-end* del AEC.
3. El callback del stream de mic (`build_mic_stream`) hace AEC sobre el mic con el
   system audio como referencia, aplica los gates `MIC_ENABLED` / `SYSTEM_ENABLED`,
   **suma mic + system en una sola muestra mono** y la escribe al WAV.
4. `stop_recording` para ScreenCaptureKit, dropea los streams y hace `finalize()`.

**Consecuencia clave**: el WAV resultante es una mezcla mono irreversible. No hay forma
de separar hablantes a posteriori.

Estado global vía `once_cell` + `AtomicBool/AtomicU64`: `RECORDER`, `PAUSED`,
`PAUSED_OFFSET_MS`, `PAUSED_BEGAN_AT_MS`, `MIC_ENABLED`, `SYS_ENABLED` (`lib.rs:42`,
**no** `SYSTEM_ENABLED`), `AEC_ENABLED`. Los gates aplican ganancia (`sys_gain` 0.72 / 0.0
en `lib.rs:621`), no omiten la escritura.

## Pipeline de transcripción actual (`whisper.rs`)

- `read_wav_as_mono_16k_f32` (`whisper.rs:424`): lee el WAV, **ya hace downmix de N
  canales promediando** (`whisper.rs:452-458`), y baja 48k→16k con boxcar de 3 + diezmado.
- Modelo cacheado en `CACHED_MODEL` (`whisper.rs:119`), se recarga si cambia el id.
- `FullParams` con `SamplingStrategy::Greedy { best_of: 1 }`. **No se usa
  `initial_prompt`, ni VAD, ni token timestamps.**
- `set_segment_callback_safe` (`whisper.rs:349`) recibe `start_timestamp` /
  `end_timestamp` en centisegundos y los emite por evento — pero al escribir a disco
  **solo se guarda el texto**: `full_lines.join("\n")` → `path.with_extension("txt")`
  (`whisper.rs:399-401`).

## Layout en disco

**Grabaciones y modelos NO comparten raíz.** Son dos árboles distintos:

- Grabaciones: `recording_dir()` (`lib.rs:759-766`) = `dirs::audio_dir()` con fallback a
  `dirs::document_dir()`, más `/Rek` → típicamente **`~/Music/Rek/`**.
  Nombre de fichero: `rek-%Y%m%d-%H%M%S.wav` (`lib.rs:769`), prefijo `rek-`, no `rekk-`.
- Modelos: `models_dir()` (`whisper.rs:129-135`) = `dirs::data_dir()/io.dbr.rekk/models`
  → `~/Library/Application Support/io.dbr.rekk/models/`.
- Convención de sidecars: `<nombre>.wav` + `<nombre>.txt` hermano. `list_recordings`
  escanea el directorio; `read_transcript` / `reveal_recording` / `delete_recording`
  derivan el `.txt` con `with_extension`.
- **Cualquier sidecar nuevo debe seguir esa convención y ser contemplado en
  `delete_recording` y `reveal_recording`.**

## Dependencias ya disponibles (no hace falta justificar añadirlas)

`serde` (derive), `serde_json`, `chrono`, `dirs`, `hound`, `ureq` (con `tls`),
`once_cell`, `cpal`, `objc2` + `objc2-av-foundation`, `block2`,
y en macOS: `screencapturekit` v6, `webrtc-audio-processing` v2 (bundled),
`whisper-rs` 0.16 (metal).

Frontend: solo `react`, `react-dom`, `@tauri-apps/api`, `@tauri-apps/plugin-opener`.

## Permisos / capabilities

`src-tauri/capabilities/default.json` lista los permisos concedidos. Plugins nuevos
(`global-shortcut`, `dialog`, `fs`, `notification`…) requieren:
1. Añadir la crate a `Cargo.toml` y el `.init()` en el builder de `run()`.
2. Añadir el paquete npm correspondiente.
3. **Añadir el permiso a `default.json`** — si no, la llamada falla en runtime.

## Restricciones de diseño (no negociables)

- **Local-first.** Nada sale de la máquina sin opt-in explícito del usuario y aviso claro
  en la UI. Es la razón de ser del proyecto frente a call.md / Granola.
- **La ventana es pequeña y de tamaño variable**: `WINDOW_CLOSED = 472×240` y
  `WINDOW_OPEN = 472×700` (`src/App.tsx:88-89`), conmutados con `setSize` al abrir/cerrar
  el drawer. El ancho de 472 px es la restricción dura; la altura de 700 px da margen
  razonable al contenido del drawer. Cualquier UI nueva entra en el drawer existente o en
  una pestaña nueva del drawer; no se abren ventanas modales grandes.
- **Estética LCD handheld.** Reutilizar las variables y clases de `App.css`; no
  introducir librerías de UI.
- **Compatibilidad hacia atrás**: las grabaciones antiguas (WAV mono, `.txt` plano, sin
  sidecar) deben seguir listándose y abriéndose sin romper.

## Hueco conocido: NO hay persistencia de configuración

Verificado sobre el código: no existe `localStorage`, ni `@tauri-apps/plugin-store`, ni
fichero de settings, ni tabla. Los únicos `fs::write`/`create_dir_all` del repo son el
directorio de grabaciones (`lib.rs:764`), el de modelos (`whisper.rs:133`), la descarga
del modelo (`whisper.rs:212`) y el `.txt` del transcript (`whisper.rs:401`).

Consecuencia actual: **el modelo y el idioma seleccionados se pierden en cada arranque.**

Los planes `05`, `06` y `07` necesitan los tres persistir config. **No deben inventar
tres mecanismos distintos.** Hace falta un `config.rs` único (fichero JSON en el app
data dir, escritura atómica temp+rename como en `whisper.rs:253`) del que cuelguen las
secciones de cada feature, y que de paso arregle el modelo/idioma. Ver
`04-config-persistence.md`.

## Contrato compartido: el sidecar `.json`

Varios planes dependen de un mismo artefacto. Se fija aquí el **mínimo** que todos
pueden asumir. El plan `02` es el dueño del esquema y puede ampliarlo, pero **no
puede renombrar ni eliminar** estos campos sin que los planes `03`, `06` y `08` se
actualicen en consecuencia.

`<nombre>.json`, hermano de `<nombre>.wav`:

```jsonc
{
  "version": 1,
  "audio": "rek-20260811-103000.wav",
  "created_at": "2026-08-11T10:30:00Z",   // RFC3339
  "duration_ms": 1834000,
  "model": "small",
  "language": "es",                        // detectado
  "channels": { "mic": true, "system": true },
  "segments": [
    {
      "index": 0,
      "start": 12.34,                      // segundos
      "end": 15.02,
      "speaker": "me" | "them" | null,     // null = grabación mono legacy
      "text": "…"
    }
  ],
  "marks": [ { "at_ms": 421000, "label": null } ],  // plan 07
  "summary": null                                    // plan 06
}
```

Reglas para todos:

- Ausencia de sidecar ⇒ grabación legacy. Hay que degradar con elegancia leyendo el
  `.txt`, nunca fallar.
- El `.txt` se **sigue escribiendo** siempre, para no romper nada existente.
- `speaker: null` es un valor legítimo y todo consumidor debe tratarlo.

## Orden de implementación y dependencias

```
04 config  ──┬──────────────────────────► 05 webhook
             ├──────────────────────────► 06 resumen
             └──────────────────────────► 07 marcas/atajos/tray
                                                │
01 estéreo ──► 02 sidecar ──┬──► 03 exports    │
                            ├──► 06 resumen ◄──┘
                            └──► 08 import
```

- **`04` va primero.** Sin él, los planes 05/06/07 construyen tres persistencias distintas.
- **`02` es el cuello de botella** de la mitad derecha: 03, 06, 07 y 08 escriben o leen el
  sidecar. Conviene hacer `01`+`02` como un solo bloque, porque `02` necesita el campo
  `speaker` que produce `01`.
- `08` (import) es el único independiente del resto una vez existe `02`.
- Orden sugerido: **04 → 01 → 02 → 03 → 07 → 05 → 06 → 08**, dejando los dos `L`
  (06 y 08) al final.

## Puntos de coordinación abiertos entre planes

1. **Quién crea el sidecar primero.** El plan `07` drena las marcas a un sidecar mínimo ya
   en `stop_recording`, para no perderlas si el usuario nunca transcribe. El plan `02`
   asumía que lo crea la transcripción. Su política de *read-merge-write* lo absorbe, pero
   `02` debe contemplar explícitamente un sidecar preexistente **sin `segments`**.
2. **Sidecar sin transcript.** Derivado de lo anterior: `has_sidecar == true` deja de
   implicar "tiene transcripción". La UI del drawer de ficheros y el `RecordingEntry` del
   plan `02` deben distinguir ambos estados.
3. **Coste de `list_recordings`.** El plan `02` reconoce que su optimización ahorra
   alocación pero no I/O ni parseo: con `serde_json` estándar no se puede saltar el array
   `segments` sin leerlo. Sin resolver para bibliotecas grandes.
4. **La API key del plan `06`** se guarda en claro en el `config.json` del plan `04`.
   Mitigado a permisos `0600`; ver `04-config-persistence.md` §3.6.

## Formato esperado de cada plan

Cada fichero `docs/plans/NN-*.md` debe contener:

1. **Objetivo** — una frase.
2. **Estado actual** — qué existe hoy y qué falta, con referencias `fichero:línea`.
3. **Diseño** — decisiones y alternativas descartadas con su porqué.
4. **Cambios por fichero** — lista concreta: qué struct/función/comando se añade o toca.
5. **Contratos** — firmas de comandos Tauri, payloads de eventos, esquemas JSON.
6. **Migración / compatibilidad** — qué pasa con las grabaciones existentes.
7. **Plan de verificación** — cómo se comprueba a mano (no hay tests en el repo).
8. **Riesgos** y **estimación** (XS/S/M/L).

Los planes describen el trabajo; **no se escribe código de producción todavía**.
Snippets ilustrativos cortos sí, implementación completa no.
