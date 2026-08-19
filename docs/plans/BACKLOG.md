# Backlog — features evaluadas y aplazadas

> Research del **14 de agosto de 2026**, sobre el repo en `v0.2.0` (planes 01–14
> implementados). Recoge lo que **no** entra en la tanda de los planes 15/16/17 y por qué,
> con los hallazgos técnicos que costaron el research para no repetirlo.
>
> Esto no son planes. Cuando una de estas entradas se active, se escribe su
> `docs/plans/NN-*.md` con el formato de `00-CONTEXT.md` §"Formato esperado de cada plan".

## Qué sí está en marcha

| Plan | Feature | Estado |
|---|---|---|
| [15](./15-vad-and-initial-prompt.md) | VAD Silero + prompt inicial y glosario | implementado, pendiente verificación manual |
| [16](./16-live-transcription.md) | Transcripción en vivo mientras se graba | planificado, a la espera de verificar el 15 |
| [17](./17-transcript-search.md) | Búsqueda en la biblioteca | implementado, pendiente §7.4 (medición) |

---

## B1 · Firma, notarización y auto-updater

**Qué.** Developer ID Application, notarización y *stapling* en el pipeline de release, más
`tauri-plugin-updater` para actualizaciones dentro de la app.

**Por qué importa.** Es el mayor freno de adopción y no es un problema técnico. Hoy el
README manda al usuario a `xattr -dr com.apple.quarantine` o a un right-click → Open, y
cada versión nueva es una descarga manual del DMG. Además hay una deuda propia del
desarrollo: cada rebuild produce una firma ad-hoc distinta, que macOS trata como otra app,
lo que obliga al `tccutil reset` que el botón de Setup ya automatiza (README,
"Phantom permissions after a rebuild"). Firmar de verdad hace desaparecer ese problema.

**Hallazgos del research.**

- Cuenta de Apple Developer: **99 USD/año**. Con cuenta gratuita **no se puede notarizar**;
  la app seguiría apareciendo como no verificada.
- Tauri hace el `codesign` solo con `APPLE_SIGNING_IDENTITY` puesto; la notarización
  necesita su combinación de variables de entorno y el stapling es automático salvo
  `--skip-stapling`.
- El updater necesita un par de claves generado con la CLI del plugin, y una fuente de
  actualizaciones que puede ser un **JSON estático** — no hace falta servidor propio; las
  Releases de GitHub que el pipeline ya produce sirven.

**Estado actual del repo.** `.github/workflows/build.yml` no tiene ninguna variable
`APPLE_*`, y `src-tauri/Cargo.toml` no incluye `tauri-plugin-updater`.

**Dependencias.** Ninguna técnica. Solo la decisión de pagar los 99 USD/año. **Bloquea a
B2**: el prompt de TCC de los Core Audio taps solo aparece en un binario correctamente
firmado.

**Por qué no ahora.** Es la única entrada de esta lista que no se decide leyendo código.
En cuanto haya cuenta, es lo primero que debería entrar.

**Estimación: S** (más el coste anual).

---

## B2 · Core Audio process taps en lugar de ScreenCaptureKit

**Qué.** Capturar el audio de sistema con Core Audio Process Taps, con ScreenCaptureKit
como fallback para macOS < 14.2.

**Por qué importa.** Elimina de un golpe la peor arista de producto de la app: el permiso
de **Screen Recording completo**, que el README dedica una sección entera a justificar.
Con taps basta `NSAudioCaptureUsageDescription` (permiso solo de audio), desaparece el
indicador morado de grabación de pantalla en la barra de menús, y se abre una feature nueva
que hoy es imposible: **tap por aplicación** — grabar solo Zoom, sin Spotify ni las
notificaciones del sistema.

**Hallazgos del research.**

- Los process taps existen desde **macOS 14.2**; capturan solo el audio *saliente* de una
  app, no el micro. Eso encaja: el micro ya lo lleva CPAL.
- Crear un tap dispara el prompt de TCC de `NSAudioCaptureUsageDescription`, y **solo en un
  binario correctamente firmado** → de ahí la dependencia de B1.
- La caracterización que confirma el diagnóstico del README: ScreenCaptureKit tiene "forma
  de grabación de pantalla" (permiso de pantalla, indicador en la barra de menús,
  infraestructura de captura de vídeo) para una feature que es solo de audio; los taps son
  el camino limpio de solo audio.
- No hay bindings de Rust conocidos: habría que envolver la API con `objc2`, que ya está
  en `Cargo.toml` con seis crates de la familia.

**Dependencias.** B1 (firma). Hay que **mantener los dos caminos**: `SystemAudioCapture`
(`system_audio.rs`) sigue siendo el fallback para macOS 11–14.1, que el README declara
soportados. Ambos deben alimentar el mismo `SharedSystemAudio` y hacer de *far-end* del AEC
sin que `write_stereo_samples` note la diferencia.

**Por qué no ahora.** Requiere B1 antes de poder probarse, y significa un segundo camino de
captura con su propia matriz de verificación por versión de macOS. Es el trabajo más
valioso de esta lista y también el que más riesgo de regresión trae al núcleo que ya
funciona.

**Estimación: L.**

---

## B3 · Diarización del canal de sistema

**Qué.** Separar a los participantes remotos dentro del canal `them`, que hoy es un único
hablante.

**Por qué importa.** El plan 01 dio atribución binaria gratis a partir de la separación
física de canales: `me` (micro) vs `them` (sistema). Tres personas al otro lado siguen
siendo un solo `them`. Es el hueco más visible del transcript en una reunión real.

**Hallazgos del research.**

- **Solo hay que diarizar un canal.** El izquierdo es siempre `me` por construcción
  (`whisper.rs:139`). Eso reduce el problema a la mitad y evita el caso difícil de la
  diarización general (dos hablantes en el mismo micro).
- **sherpa-onnx** es el camino con ONNX: exporta `pyannote-segmentation-3.0` y trae
  extracción de *embeddings* de hablante y *clustering*. Corre en CPU, **sin Apple Neural
  Engine**, con la latencia y el consumo que eso implica.
- **FluidAudio** es la referencia en rendimiento en Apple Silicon: modelos CoreML,
  **0.017 RTF (≈60× tiempo real) en un M1**, por delante de pyannote en una Tesla V100. El
  problema es que es un SDK de **Swift**, no de Rust: habría que envolverlo o portar los
  modelos CoreML.
- La diarización local ya es funcionalidad de mercado, no investigación: MacWhisper (beta),
  Hapi (pyannote + WeSpeaker + VBx + ECAPA-TDNN), MacParakeet y Meetily la traen.

**Dependencias.** El sidecar necesitaría pasar de `speaker: "me" | "them" | null` a
identidades múltiples (`them-1`, `them-2`…), y eso toca el **contrato compartido** de
`00-CONTEXT.md`: exports (plan 03), resumen (plan 06) y webhook (plan 05) leen ese campo.
Cualquier cambio ahí es un plan con sección de migración propia.

**Por qué no ahora.** Es el trabajo más caro de la lista, y su valor sube mucho si el
transcript en vivo (plan 16) ya existe. Encadena mejor después.

**Estimación: L.**

---

## B4 · Motor de transcripción alternativo

**Qué.** Un segundo backend de ASR junto a whisper.cpp: **Parakeet TDT v3** o el
**SpeechAnalyzer / SpeechTranscriber** de Apple.

**Por qué importa.** Velocidad, y en el caso de Apple, eliminar la descarga de modelo. Hoy
el requisito de entrada de la app son ~600 MB de `small` antes de transcribir nada.

**Hallazgos del research.**

- **Apple SpeechAnalyzer / SpeechTranscriber** (macOS 26, WWDC25): sustituyen a
  `SFSpeechRecognizer`, son **solo on-device**, y en una prueba publicada transcribieron un
  fichero de 7 GB **2,2× más rápido que MacWhisper con Large V3 Turbo** sin diferencia
  apreciable de calidad. Encajan con el local-first sin matices y **no descargan nada**. El
  precio: macOS 26+ y menos control sobre el decode (nada de `initial_prompt` ni de los
  parámetros del plan 15).
- **Parakeet TDT 0.6B v3**: 25 idiomas incluido español, y en los números publicados por
  NVIDIA ~3 333× tiempo real en Apple Silicon frente a ~146× de Whisper Large V3. La otra
  cara: su ecosistema es NVIDIA, con un único camino de inferencia optimizado, frente a los
  cuatro de Whisper (whisper.cpp, faster-whisper, WhisperKit, MLX).
- Hay opinión publicada en ambas direcciones: hay quien elige `large-v3-turbo` sobre
  Parakeet para producción precisamente por madurez de ecosistema.

**Dependencias.** El repo ya tiene el preset `large-v3-turbo` (`whisper.rs:69`), así que la
mejora barata de velocidad está disponible hoy sin plan alguno. Un backend nuevo exige
abstraer el motor detrás de `transcribe_pass` — el mismo tipo de abstracción que
`summarize.rs` §3.3 hizo para los proveedores de LLM, con la misma advertencia de no
inventar la abstracción antes del segundo caso real.

**Por qué no ahora.** El plan 15 cambia los parámetros del decode de whisper.cpp; medir un
motor nuevo contra un baseline que se está moviendo no dice nada. Primero 15, luego medir.

**Estimación: M.**

---

## B5 · Re-proceso en lote

**Qué.** Re-transcribir varias grabaciones de una vez con otro modelo o otro idioma.

**Por qué importa.** Cada mejora del pipeline —el plan 15 es la primera— crea el deseo de
aplicarla a lo que ya está grabado. Hoy solo hay REDO de una en una (plan 10 §3.4).

**Estado.** Ya declarado fuera de alcance con su razón en **plan 10 §3.5**: las pasadas
deben ser secuenciales (el plan 01 §3.6 descartó la concurrencia sobre Metal), y una cola
larga necesita progreso por elemento, cancelación parcial y recuperación ante fallo a
mitad. Eso es un plan propio, no un añadido.

**Dependencias.** El `INFERENCE_LOCK` que introduce el plan 16 §3.2 es exactamente la pieza
que una cola necesita para convivir con el vivo. Después de 16, esto es más barato.

**Por qué no ahora.** Nada urge hasta que el plan 15 esté verificado y haya una razón real
para reprocesar la biblioteca entera. Entonces sí.

**Estimación: M.**

---

## B6 · Detección de reunión y calendario

**Qué.** Detectar que empieza una llamada (app en primer plano es Zoom/Meet/Teams **y** hay
audio de sistema) y ofrecer grabar; leer el calendario local con EventKit para titular la
grabación y guardar los asistentes.

**Por qué importa.** Es la feature con más valor percibido por línea de código de toda la
lista, y sigue siendo 100 % local: EventKit lee el `Calendar.app` de la máquina, sin OAuth,
sin nube, sin bot que se une a la llamada. Ataca el fallo más común del producto —olvidarse
de pulsar grabar— y de paso arregla que las grabaciones se llamen `rek-20260814-103000`
en vez de por el nombre de la reunión.

**Hallazgos del research.** Es funcionalidad estándar del mercado en 2026, y la variante
local (Meetily) funciona "con Zoom, Teams, Meet y cualquier cosa que produzca audio en la
máquina" precisamente por no depender de integraciones por plataforma. Las suites de nube
hacen algo distinto y más invasivo: conectar el calendario y **unir un bot** a la llamada.
La versión local no necesita nada de eso.

**Dependencias.** Permiso de calendario (un TCC más que explicar en Setup, que ya gestiona
dos), y `objc2` para EventKit. El offer-to-record necesita un sitio en la UI: probablemente
la notificación del sistema, no la ventana, que puede estar oculta.

**Por qué no ahora.** Añade un tercer permiso de macOS a una app cuya historia de permisos
ya es la parte más frágil de la primera ejecución. Va detrás de B1/B2, cuando esa historia
esté limpia.

**Estimación: M.**

---

## B7 · Nombrar hablantes y editar el transcript

**Qué.** Renombrar `them` → "Ana", corregir una línea mal transcrita, y que los exports
(plan 03), el resumen (plan 06) y el webhook (plan 05) usen esos nombres.

**Por qué importa.** Un transcript de reunión con nombres reales es un documento
compartible; con `M` / `T` es una nota personal. Y `whisper.rs` no tiene forma de arreglar
un nombre propio mal transcrito salvo re-transcribir entero (el glosario del plan 15 mitiga,
no resuelve).

**Dependencias.** Sube mucho de valor **después de B3**: nombrar dos hablantes cuando solo
hay dos etiquetas posibles es de utilidad limitada. Y editar texto en el sidecar abre una
pregunta que hoy no existe: qué pasa con las ediciones cuando se pulsa REDO. El patrón está
resuelto para marcas y resumen —el *read-merge-write* de `whisper.rs:1064-1076`— pero el
texto editado no es un campo aparte, es el mismo que la transcripción reescribe.

**Por qué no ahora.** La pregunta de arriba merece su propio diseño, y va después de B3.

**Estimación: M.**

---

## B8 · Chatear con la grabación

**Qué.** Preguntar sobre el transcript con el proveedor de LLM que ya configura el plan 06.

**Estado.** Evaluado y aplazado con argumentos en **plan 06 §3.14**, que siguen vigentes:
(a) una UI de chat no cabe con decoro en un drawer de 472 px sin dejar de ser "handheld";
(b) no hay modelo de persistencia de conversaciones; (c) es la función PRO de Meetily y
copiarla sin aportar algo distinto no mueve la aguja. Lo técnico ya está resuelto —el
proveedor, el streaming y la cancelación existen en `summarize.rs`.

**Por qué no ahora.** El bloqueo es de diseño de ventana, no de backend. Si algún día se
hace, empieza por decidir dónde vive, y esa decisión afecta a la restricción de 472 px que
`00-CONTEXT.md` declara no negociable.

**Estimación: L.**

---

## B9 · Modo dictado global

**Qué.** Push-to-talk desde cualquier app, transcribir y pegar el texto en el campo activo.

**Por qué está aquí.** Reutilizaría casi todo lo que ya existe —hotkeys globales (plan 07),
whisper, VAD (plan 15), captura de micro— y es un nicho grande y activo: superwhisper,
MacParakeet, MacWhisper y Spokenly viven ahí.

**Por qué no ahora.** No es una feature de Rekk, es **otro producto dentro del mismo
binario**. Rekk graba reuniones y las transcribe con atribución de hablante; el dictado es
latencia mínima, sin fichero, sin sidecar, sin marcas, y necesita permiso de accesibilidad
para escribir en otras apps. Cabe hacerlo, pero es una decisión de rumbo que se toma
explícitamente, no una entrada de roadmap que se cuela por afinidad técnica.

**Estimación: L.**

---

## Fuentes del research

- Core Audio Taps: [Recall.ai — deep dive](https://www.recall.ai/blog/core-audio-taps) ·
  [Capturing System Audio on macOS in 2026](https://dgrlabs.co/blog/2026-04-25-capturing-system-audio-on-macos-in-2026.html)
- VAD en whisper.cpp: [issue #3003 (Silero built-in)](https://github.com/ggml-org/whisper.cpp/issues/3003) ·
  [issue #3450 (Silero V6)](https://github.com/ggml-org/whisper.cpp/issues/3450)
- Motores: [Whisper large-v3-turbo vs Parakeet TDT vs Distil-Whisper en Apple Silicon](https://contracollective.com/blog/whisper-large-v3-turbo-vs-parakeet-tdt-vs-distil-whisper-m5-max-mlx-2026) ·
  [Parakeet vs Whisper](https://spokenly.app/blog/parakeet-vs-whisper) ·
  [por qué elegir large-v3-turbo](https://www.arunbaby.com/speech-tech/0073-whisper-vs-parakeet-asr-decision/)
- Apple Speech: [WWDC25 — SpeechAnalyzer](https://developer.apple.com/videos/play/wwdc2025/277/) ·
  [MacStories — hands-on vs Whisper](https://www.macstories.net/stories/hands-on-how-apples-new-speech-apis-outpace-whisper-for-lightning-fast-transcription/)
- Diarización: [FluidAudio](https://deepwiki.com/FluidInference/FluidAudio) ·
  [sherpa-onnx speaker diarization](https://k2-fsa.github.io/sherpa/onnx/speaker-diarization/index.html) ·
  [near-real-time diarization on CoreML](https://inference.plus/p/low-latency-speaker-diarization-on)
- Distribución: [Tauri — macOS code signing](https://v2.tauri.app/distribute/sign/macos/) ·
  [Tauri — updater plugin](https://v2.tauri.app/plugin/updater/)
- Competencia local: [8 Best Local AI Meeting Note Takers for Mac (2026)](https://heymumble.com/blog/local-ai-meeting-note-takers-mac) ·
  [MacParakeet](https://macparakeet.com/)
