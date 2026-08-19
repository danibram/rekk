# 15 · VAD Silero y prompt inicial

> **Estado: implementado.** En `whisper.rs`: `VAD_MODEL_FILE`/`VAD_MODEL_URL`/
> `VAD_MODEL_BYTES`/`VAD_PROGRESS_ID`, `vad_model_path`, `ensure_vad_model`,
> `download_file` extraído de `download_model_inner`, `vad_params`,
> `register_prompt`, `build_prompt`, `is_prompt_echo`, `DecodeSettings`,
> `DecodeInfo` y el campo `decode` del sidecar, más el bloque de VAD/prompt en
> `transcribe_pass` y el descarte del eco dentro del callback de segmentos. En
> `config.rs`: `vad` y `prompt_terms` en `WhisperSettings`, `validate_prompt_terms`,
> `set_whisper_decode_settings` y el arreglo de `set_whisper_settings`. En
> `App.tsx`/`App.css`: sección `DECODING` con toggle y glosario, y la barra de
> progreso del modelo VAD. 6 tests Rust nuevos (220 en verde,
> `cargo test --lib`), `npm test` y `npm run build` en verde. Pendiente
> verificación manual: §7.1-§7.5, §7.7 y §7.8, que necesitan el binario compilado
> y audio real.
>
> Desviaciones respecto a lo planificado:
>
> - **El repo y el tamaño del modelo VAD estaban mal en el borrador** y se
>   corrigieron antes de implementar: `ggerganov/whisper.cpp` da 404, el fichero
>   vive en `ggml-org/whisper-vad` y pesa 885 098 bytes, no ~2 MB (§3.1).
> - **Un fallo no previsto que el plan no vio:** `scan_imported` (`whisper.rs`)
>   trata cualquier `.bin` de `models_dir()` que no reclame un preset como un
>   modelo importado por el usuario, así que el VAD habría aparecido en la lista
>   de Setup como seleccionable. Añadida la exclusión y su test.
> - Los setters de `whisper-rs` no se llaman como suponía el §3.4:
>   `set_min_silence_duration`, `set_speech_pad` (entero) y
>   `set_max_speech_duration`. Los valores son los de la tabla.
> - El descarte del eco del prompt se hace **dentro del callback**, no después de
>   `full()`: así el segmento no llega a emitirse por `transcript-segment` y la UI
>   nunca lo muestra. Se comprueba "nada aceptado aún" en vez del número de
>   segmento, lo que además mantiene los índices contiguos cuando se descarta.

## 1. Objetivo

Dejar de decodificar silencio: activar el VAD nativo de `whisper.cpp` y condicionar el
decoder con un prompt inicial, para eliminar las alucinaciones en los tramos mudos y
mejorar ortografía y nombres propios.

## 2. Estado actual

`transcribe_pass` (`whisper.rs:720`) configura el decode con lo mínimo:

```rust
let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });  // whisper.rs:765
params.set_language(lang_arg);                                              // whisper.rs:771
params.set_translate(false);
params.set_print_special(false);
params.set_print_progress(false);
params.set_print_realtime(false);
params.set_print_timestamps(false);
```

No hay `set_vad_*`, ni `set_initial_prompt`, ni `no_speech_thold`, ni fallback de
temperatura. Consecuencia: **el decoder ve el silencio entero**. En una grabación de
reunión eso es la mayor parte del audio, y en el canal de sistema (`ChannelSel::Right`)
puede ser todo menos unos minutos. Whisper responde a silencio largo inventando texto
—el clásico "Gracias por ver el vídeo", subtítulos de YouTube, repeticiones— y además
tarda en decodificarlo.

Hoy solo hay una defensa, y es de grano grueso: `had_signal` (`whisper.rs:734`) marca un
canal como vacío si nunca superó `0.0005`. Basta un pico de ruido para que un canal
mudo se decodifique íntegro.

Verificado en la crate que ya está en `Cargo.toml` — **no hace falta bump**:
`whisper-rs` 0.16 expone la API completa de VAD.

- `FullParams::set_vad_model_path(Option<&str>)` — `whisper_params.rs:834`
- `FullParams::set_vad_params(WhisperVadParams)` — `whisper_params.rs:847`
- `FullParams::enable_vad(bool)` — `whisper_params.rs:822`, y **`panic!` si el path no
  se ha puesto antes** (`whisper_params.rs:823-825`)
- `WhisperVadParams`, `WhisperVadContext`, `detect_speech`, `segments_from_probs` —
  `whisper_vad.rs` (el camino autónomo, que el plan 16 necesitará para trocear en vivo)

El modelo VAD es un fichero aparte del modelo de transcripción, y hoy nada lo descarga:
`MODELS` (`whisper.rs:28-82`) solo lista pesos de Whisper y `download_model_inner`
(`whisper.rs:610`) solo sabe resolver un `ModelPreset`.

## 3. Diseño

### 3.1 El modelo VAD no entra en `MODELS`

`ggml-silero-v5.1.2.bin` pesa **885 098 bytes** (~865 KB) y **no está en el repo de Hugging
Face que la app ya usa**: `ggerganov/whisper.cpp` devuelve 404 para ese fichero. Vive en un
repo distinto, `ggml-org/whisper-vad` (verificado con `curl -sIL`, 14/08/2026):

```
https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v5.1.2.bin
```

Esto refuerza el refactor de §3.2: la URL base no es la misma, así que `download_file`
tiene que recibir una URL completa y no un nombre de fichero que se concatena a la
constante de `whisper.rs:620-623`.

Aun así **no** se añade como un preset más de `MODELS`:

- La lista de modelos se lee como *"cuánto disco me cuesta y cuánta calidad me da"*, y
  se pinta como filas seleccionables en Setup. Un fichero que no se puede elegir como
  modelo de transcripción no pertenece a esa lista.
- `fallback_model` (`whisper.rs:450`) elige el primer modelo descargado cuando se borra
  el activo. Un VAD en la lista sería un candidato válido y dejaría la app apuntando a
  un fichero que no puede transcribir.
- `statuses_in` (`whisper.rs:402`) y el `available_models` del frontend tendrían que
  aprender a excluirlo en todos los sitios: más código que tratarlo aparte desde el
  principio.

En su lugar, constantes propias y una ruta propia junto a `model_path`:

```rust
const VAD_MODEL_FILE: &str = "ggml-silero-v5.1.2.bin";
const VAD_MODEL_URL: &str =
    "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v5.1.2.bin";
/// `Content-Length` real, mismo criterio que los presets de `MODELS`.
const VAD_MODEL_BYTES: u64 = 885_098;
pub fn vad_model_path() -> Result<PathBuf, String>;  // models_dir()/VAD_MODEL_FILE
```

Comparte `models_dir()` (`whisper.rs:317`) con los pesos de Whisper. Es un fichero de
modelo y ahí es donde el usuario espera encontrarlo cuando abra la carpeta; separarlo en un
directorio propio por 865 KB sería un árbol más que documentar en `00-CONTEXT.md`.

El nombre lleva la versión dentro, así que se **pinnea** por construcción: si Hugging
Face publica una v6, este fichero sigue existiendo y nada se rompe por sorpresa.
Adoptarla sería cambiar una constante, con su propia verificación.

### 3.2 Descarga: automática, silenciosa y no bloqueante del resultado

`download_model_inner` (`whisper.rs:610`) ya hace todo lo necesario —temporal `.part`,
progreso throttleado a 120 ms, cancelación, `rename` atómico— pero está atado a un
`ModelPreset`. Se extrae la parte genérica:

```rust
fn download_file(app: &AppHandle, url: &str, dest: &Path,
                 expected_bytes: u64, progress_id: &str) -> Result<(), String>;
```

`download_model_inner` pasa a ser un envoltorio de tres líneas sobre ella, y
`ensure_vad_model(app)` la llama con `progress_id: "vad"`. El evento
`model-download-progress` ya lleva el campo `model` (`whisper.rs:100`) y el frontend
indexa por él, así que la barra de progreso existente sirve sin tocar la UI.

Regla dura: **si la descarga del VAD falla, la transcripción sigue sin VAD.** El usuario
pidió transcribir; el VAD es una mejora del cómo. Se avisa una vez por sesión con el
mecanismo de toast que ya existe y se continúa. Fallar la transcripción entera por un
fichero de 865 KB sería cambiar una degradación por una regresión.

**Alternativa descartada — empotrar el `.bin` con `include_bytes!`:** +865 KB en el binario
de todas las descargas del DMG, un artefacto más que actualizar a mano en cada release,
y no ahorra nada: `whisper_vad_init_from_file_with_params` quiere una ruta en disco, así
que habría que escribirlo igualmente.

### 3.3 Orden de llamadas: obligatorio, no estilístico

`enable_vad` hace `panic!` si `vad_model_path` es nulo (`whisper_params.rs:823`). Y
`set_vad_model_path(None)` además pone `vad = false` (`whisper_params.rs:840`). Por
tanto el único orden correcto, y el camino de "sin VAD" es no llamar a nada:

```rust
// `Some` solo si el fichero existe en disco: no basta con que la config lo pida.
if let Some(vad_path) = vad_ready {
    params.set_vad_model_path(Some(&vad_path));
    params.set_vad_params(vad_params());
    params.enable_vad(true);            // siempre el último
}
```

Un `panic!` dentro de `transcribe_pass` se lleva el hilo de la transcripción con el
`CACHED_MODEL` bloqueado (`whisper.rs:753`), dejando la app sin poder transcribir hasta
reiniciar. Es la razón de que esto sea una sección del plan y no un detalle.

### 3.4 Parámetros del VAD, y por qué se desvían de los defaults

Los defaults de `whisper.cpp` están pensados para clips, no para reuniones de dos horas:

| Parámetro | Default | Aquí | Por qué |
|---|---|---|---|
| `threshold` | 0.5 | **0.5** | Sin tocar. Subirlo se come el habla baja, que es justo el caso "yo lejos del micro". |
| `min_speech_duration_ms` | 250 | **250** | Sin tocar. |
| `min_silence_duration_ms` | 100 | **300** | Con 100 ms se corta en cada respiración: el decoder pierde el contexto de la frase y la puntuación se degrada. |
| `speech_pad_ms` | 30 | **200** | 30 ms se come la consonante inicial. 170 ms extra por tramo no cuestan nada aquí. |
| `max_speech_duration_s` | `FLT_MAX` | **20.0** | Whisper solo atiende a una ventana de 30 s; un monólogo de diez minutos como un único tramo no le cabe. |
| `samples_overlap` | 0.1 | **0.1** | Sin tocar. |

Viven en constantes de `whisper.rs`, **no en `config.rs`**: son cuatro números sin
significado para quien no haya leído esta tabla, y el Setup de 472 px no tiene sitio
para ellos. Si algún día hacen falta expuestos, es una sección nueva de config, no una
razón para adelantarla ahora.

### 3.5 Prompt inicial: dos usos distintos en el mismo campo

`set_initial_prompt` condiciona el estilo del decoder. Se usa para dos cosas:

**(a) Registro ortográfico.** Una frase corta, en el idioma de la transcripción, cuyo
único trabajo es que el modelo escriba con mayúsculas y signos. Un prompt en inglés
sobre audio en español arrastra al decoder hacia el inglés, así que es **por idioma**:

```
es → "Transcripción de una reunión de trabajo. Puntuación y mayúsculas correctas."
en → "Transcript of a work meeting. Correct punctuation and capitalisation."
```

Con `language == "auto"` (`whisper.rs:766-770`) **no se pone prompt de registro**: no se
sabe en qué idioma escribirlo y el idioma equivocado sesga la propia detección. Es una
decisión, no un olvido — el precio de `auto` es quedarse sin esta mejora.

**(b) Glosario del usuario.** Lo que de verdad mueve la aguja: nombres propios, siglas y
jerga. Un campo de texto libre en Setup, concatenado al prompt de registro. Es lo que
arregla que "Seedtag" salga como "sitag" en cada línea.

Límite: `whisper.cpp` trunca el prompt a 224 tokens y el prompt compite con el contexto
real. Se capa a **200 caracteres**, validado en `config.rs` con el mismo patrón que
`validate_audio_gain` (`config.rs:422`), y con el límite dicho en la UI.

**Riesgo conocido — el eco del prompt:** el modelo puede emitir el prompt como si fuera
transcripción, típicamente en el primer segmento. Mitigación en dos capas:

1. Prompts cortos y que no se puedan confundir con contenido de una reunión.
2. Una función pura `is_prompt_echo(text: &str, prompt: &str) -> bool` —normaliza a
   minúsculas sin signos y compara el solapamiento de palabras contra un umbral de
   0.8— aplicada **solo al primer segmento de cada pasada**, con tests. Aplicarla a
   todos los segmentos sería un filtro capaz de tragarse habla real.

### 3.6 Lo que no se toca: `no_speech_thold` y el fallback de temperatura

`whisper-rs` también expone `set_no_speech_thold` y `set_temperature_inc`, y ambos
atacan el mismo síntoma. **No se tocan en este plan**: con el VAD activo el silencio ya
no llega al decoder, así que cambiarlos a la vez haría imposible saber cuál de los tres
ejes arregló (o rompió) qué. Si tras la verificación de §7 siguen apareciendo
alucinaciones, es un plan propio con una hipótesis propia.

### 3.7 Sidecar: dejar constancia de cómo se decodificó

Un campo opcional en `TranscriptDoc` (`whisper.rs:225`):

```jsonc
"decode": { "vad": true, "prompt": true }
```

`#[serde(default, skip_serializing_if = "Option::is_none")]`, así que los sidecars
existentes siguen leyéndose y los nuevos sin VAD no engordan. Sirve para lo único que
importa aquí: mirar una transcripción vieja y ruidosa y saber si merece un REDO o si ya
salió con VAD y el problema es otro. No renombra ni elimina nada del contrato de
`00-CONTEXT.md`.

### 3.8 UI y default

En Setup → whisper, dos controles nuevos:

- `VAD [on]` — toggle, default **on**. Existe porque hay un caso real en el que el VAD
  estorba: audio muy troceado, con música de fondo o con habla muy solapada, donde se
  puede comer principios de frase. Quien lo sufra necesita poder apagarlo sin recompilar.
- `GLOSSARY` — campo de texto de una línea, con el contador de caracteres.

## 4. Cambios por fichero

- **`src-tauri/src/whisper.rs`**: `VAD_MODEL_FILE`/`VAD_MODEL_BYTES`, `vad_model_path`,
  `ensure_vad_model`, extracción de `download_file` desde `download_model_inner`,
  bloque de VAD y `set_initial_prompt` en `transcribe_pass` (`whisper.rs:765-776`),
  `vad_params()`, `is_prompt_echo`, `build_prompt(language, terms)`, campo `decode` en
  `TranscriptDoc` y su relleno en `transcribe` (`whisper.rs:1049-1077`).
- **`src-tauri/src/config.rs`**: `WhisperSettings` gana `vad: bool` y
  `prompt_terms: String`, **ambos con `#[serde(default = "…")]`** (ver §6), validación
  de longitud, y el comando nuevo de §5.
- **`src-tauri/src/lib.rs`**: registrar el comando nuevo en el `invoke_handler`
  (`lib.rs:3553`).
- **`src/App.tsx`**: toggle y campo en la sección whisper del drawer de setup, más el
  `model === "vad"` en el manejador de `model-download-progress` (`App.tsx:789`) para
  que la barra diga "VAD" y no un id de modelo vacío.

## 5. Contratos

```rust
/// Ajustes de decode. Separado de `set_whisper_settings` a propósito: ese comando
/// tiene dos parámetros posicionales y ya lo llama el frontend; ampliarlo rompería
/// la llamada existente.
#[tauri::command]
pub fn set_whisper_decode_settings(vad: bool, prompt_terms: String) -> Result<(), String>;
```

`get_config` (`config.rs:618`) ya devuelve el `AppConfig` completo, así que la lectura
no necesita comando nuevo.

Evento reutilizado, sin campos nuevos:

| Evento | Payload | Cambio |
|---|---|---|
| `model-download-progress` | `DownloadProgress { model, downloaded, total }` | `model` puede valer `"vad"` |

## 6. Migración y compatibilidad

- **Trampa en `config.rs`, la parte más fácil de romper.** `AppConfig` tiene
  `#[serde(default)]` sobre la sección `whisper` (`config.rs:445`), lo que solo cubre
  que **falte la clave entera**. Un `config.json` existente tiene
  `"whisper": {"model":"small","language":"es"}`, y añadir campos sin default haría
  fallar el parseo → `quarantine` (`config.rs:500`) → **el usuario pierde toda su
  configuración**. Los dos campos nuevos llevan `#[serde(default = "…")]` obligatorio, y
  el test de §7.6 cubre exactamente ese JSON antiguo.
- **Segunda trampa, en el mismo fichero.** `set_whisper_settings` (`config.rs:1036`)
  asigna con un literal de struct: `config.whisper = WhisperSettings { model, language }`.
  Con campos nuevos eso **no compila** (bien), pero la reparación perezosa —añadir
  `..Default::default()`— haría que guardar el modelo o el idioma **borre en silencio el
  glosario y el toggle de VAD**. La reparación correcta es mutar los dos campos:
  `config.whisper.model = model; config.whisper.language = language;`.
- Sidecars sin `decode` → `None`; nada en la UI depende de que exista.
- Sin modelo VAD en disco y sin red → se transcribe sin VAD, exactamente como hoy.
- Grabaciones ya transcritas no se re-procesan solas. El botón REDO (plan 10 §3.4) es la
  vía, y ahora tiene una razón visible para existir.

## 7. Plan de verificación

1. **Alucinación en silencio, el caso que justifica el plan.** Grabar 6 min: 2 min
   hablando, 4 min en silencio absoluto. Transcribir con VAD apagado → apuntar las
   líneas fantasma del tramo mudo. Repetir con VAD encendido → cero líneas después del
   minuto 2.
2. **Tiempo de decode** en la misma grabación, con y sin VAD. Anotar la mejora real; es
   el número que justifica el default `on`.
3. **El panic.** Borrar `ggml-silero-v5.1.2.bin` a mano con el toggle en `on` y
   transcribir: debe descargarlo, no petar. Cortar la red y repetir: debe transcribir
   sin VAD y avisar una vez.
4. **Glosario.** Grabar diciendo tres nombres propios que el modelo falle. Añadirlos al
   glosario, REDO, comprobar que salen bien. Meter 300 caracteres y comprobar que la UI
   lo impide antes de guardar.
5. **Eco del prompt.** Con glosario largo, mirar el primer segmento de las dos pasadas:
   no debe contener el prompt. Tests unitarios de `is_prompt_echo` con el prompt exacto,
   con el prompt más una frase real, y con una frase que comparte tres palabras.
6. **Config antigua.** Guardar un `config.json` con la sección `whisper` de dos campos,
   arrancar, y comprobar que **no** aparece un fichero de cuarentena y que el modelo y el
   idioma se conservan. Después guardar modelo desde la UI y comprobar que el glosario
   sigue ahí (la trampa de §6).
7. **`auto`.** Transcribir en `auto` y confirmar por log que no se pasó prompt de
   registro y que la detección de idioma sigue acertando.
8. **Canal mudo.** Grabar sin permiso de sistema (canal derecho vacío) y comprobar que
   la pasada `right` acaba en cero segmentos y en una fracción del tiempo.

## 8. Riesgos

- **`enable_vad` mal ordenado deja la app sin transcribir hasta reiniciar** (§3.3). Es
  el riesgo alto del plan; mitigado con un único punto de construcción de los params.
- **VAD comiéndose habla baja.** Mitigado con el toggle y con `speech_pad_ms: 200`, no
  eliminado. El caso "hablo bajito lejos del micro" es real en este producto.
- **Eco del prompt** (§3.5). Mitigado en dos capas, ninguna infalible.
- **Regresión silenciosa de config** (§6). El riesgo más caro para el usuario y el más
  barato de evitar; de ahí el test dedicado.
- **El fichero VAD cambia en Hugging Face.** Mitigado por pinnear la versión en el
  nombre; si desaparece, se degrada a sin VAD como cualquier otro fallo de descarga.

**Estimación: M.** El VAD en sí es S (una descarga y seis líneas de params), pero el
glosario toca config + UI + validación, y la trampa de migración exige tests propios.
