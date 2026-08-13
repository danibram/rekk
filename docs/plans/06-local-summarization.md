# Plan 06 — Resumen local del transcript (summarization)

> **Estado: implementado.** `src-tauri/src/summarize.rs` (nuevo: `is_local` por host,
> chunking map-reduce con umbral de palabras, prompts es/en, `stream_chat` NDJSON
> (Ollama) / SSE (compatible-OpenAI), cascada de parseo con fallback a Markdown y a
> texto crudo, estáticos `SUMMARY_CANCEL`/`SUMMARY_IN_FLIGHT`, comandos
> `get_summary_config`, `save_summary_config`, `test_summary_provider`,
> `list_ollama_models`, `is_summary_provider_local`, `generate_summary`,
> `cancel_summary`), sección `summary` tipada en `config.rs`
> (`SummaryProviderConfig`/`SummaryProviderKind` + `validate_summary_config`,
> reutilizando `validate_webhook_url`), `export.rs` actualizado para leer
> `narrative`/`key_points`/`action_items`/`parse_fallback`/`stale` directamente en vez
> de la heurística multi-clave anterior, sección `SUMMARIZATION` en Setup + sub-tabs
> `TRANSCRIPT`/`SUMMARY` en el drawer de transcript en `App.tsx`. 38 tests nuevos (24
> en `summarize.rs`, 8 en `config.rs`, 4 en `export.rs`, 2 en `whisper.rs`) — 122 en
> total pasando (`cargo test --lib`) y `npm run build` en verde.
>
> Desviaciones respecto al plan escrito:
> - **§3.10 (`stale` al re-transcribir)**: el plan lo marca como dependencia abierta
>   hacia el plan 02 (ya implementado) y como riesgo en §8 si ese plan no lo hacía —
>   en efecto no lo hacía (`whisper.rs::transcribe` conservaba el `summary` intacto sin
>   marcarlo). Se cerró aquí añadiendo `whisper::carry_over_summary` (con test propio)
>   en vez de dejarlo documentado sin más, porque el propio plan 06 exige "nunca
>   silencioso" y el coste de arreglarlo era mínimo.
> - **`is_summary_provider_local`**: comando nuevo no listado en §5.1, necesario para
>   que el aviso "sale de tu máquina" (§3.3) reaccione en el frontend sin reimplementar
>   el parseo de host en JS (Rust ya lo tenía vía `config::split_scheme_and_host`).
> - **Cancelación (§3.4)**: `stream_chat` usa los estáticos del módulo directamente en
>   vez de recibir `cancel: &AtomicBool` como parámetro — mismo estilo que
>   `whisper.rs::DOWNLOAD_CANCEL`, sin cambio de comportamiento.
> - **`summarize.rs` no está tras `#[cfg(target_os = "macos")]`**: igual que
>   `webhook.rs`, trata el sidecar como `serde_json::Value` opaco en vez de depender de
>   `whisper::TranscriptDoc`, así que no hereda la restricción de captura de audio.
> - Sin verificar (requiere Ollama real / build ejecutándose, no solo `cargo test`):
>   los 9 pasos manuales del §7 — detección de Ollama caído/sin modelos, streaming
>   real con un modelo local, map-reduce en una grabación larga, cancelación a mitad,
>   Ollama muriendo a mitad de generación, salida realmente malformada de un modelo
>   pequeño, y la franja amber a simple vista en la ventana real.

> Depende del contrato de sidecar `.json` fijado en `00-CONTEXT.md` (dueño: plan 02) y
> puede consumir `marks[]` (plan 07) si ya existen. **Ninguno de los dos existe hoy en
> el código** (ver «Estado actual»); este plan asume su forma final tal como la fija
> `00-CONTEXT.md` y documenta qué pasa si aterriza antes que ellos.

## 1. Objetivo

Añadir un comando manual "generar resumen" que, a partir del transcript de una
grabación, produce narrativa + puntos clave + action items usando un LLM — Ollama en
`localhost` por defecto, cualquier endpoint compatible-OpenAI como alternativa
opt-in con aviso explícito — y lo persiste en el campo `summary` del sidecar.

## 2. Estado actual

Lo que existe hoy, verificado en el código (no en el brief):

- **No hay sidecar `.json` en absoluto.** `transcribe_recording` (`lib.rs:361-393` →
  `whisper.rs:284-403`) escribe únicamente `<nombre>.txt` (`whisper.rs:399-401`).
  `list_recordings` (`lib.rs:785-833`) solo comprueba `path.with_extension("txt")`
  (`lib.rs:821,828`). El esquema del sidecar en `00-CONTEXT.md` es un contrato futuro
  que debe construir el plan 02. **Plan 06 no puede aterrizar en solitario**: necesita
  como mínimo un módulo de lectura/escritura del sidecar (asumo que plan 02 expone algo
  como `sidecar::read(path) -> Sidecar` / `sidecar::write(path, &Sidecar)`; si plan 02
  no lo ofrece así, este plan debe adaptarse).
- **No existe mecanismo de persistencia de configuración**, ni en Rust ni en el
  frontend. `grep`s sobre `Cargo.toml`/`package.json` no muestran plugin `store`, y
  `lang`/`activeModel` en `App.tsx` (`App.tsx:100-103` aprox., `useState`) se
  reinician a los defaults (`es`, `small`) en cada arranque. **Esto corrige una
  premisa del encargo**: no hay "cómo se guarda hoy el modelo/idioma" que imitar —
  hay que crear el mecanismo desde cero. Lo diseño aquí de forma que el plan 05
  (que según el brief también necesita config) pueda reutilizarlo.
- **Patrón de cancelación ya existente** en `whisper.rs`: `DOWNLOAD_CANCEL` /
  `DOWNLOAD_IN_FLIGHT` (`whisper.rs:125-126`), `cancel_download()` pone el flag
  (`whisper.rs:167-169`), `download_model_inner` lo comprueba en cada iteración del
  bucle de lectura (`whisper.rs:217-222`) y aborta cerrando el stream. Comando Tauri
  `cancel_model_download` (`lib.rs:408-411`) es una función trivial que delega.
  **Este plan replica ese patrón exacto** para el resumen.
- **Patrón de streaming de progreso ya existente**: `set_segment_callback_safe`
  (`whisper.rs:342-359`) emite un evento (`transcript-segment`) por cada segmento que
  produce whisper.cpp, incrementalmente, desde el mismo hilo bloqueante. Es la prueba
  de que "streaming vía evento Tauri desde un hilo bloqueante" ya es una técnica
  asentada en este código — no hay que inventar nada nuevo para el resumen.
- **Trabajo pesado ya se descarga con `spawn_blocking`**: `transcribe_recording`
  (`lib.rs:377-380`) comenta explícitamente por qué (evitar bloquear el runtime async
  de Tauri / IPC). Mismo patrón aplica aquí.
- **No hay ningún `trait` en el código Rust actual** (`grep -rn "trait " src-tauri/src`
  no devuelve nada salvo `unsafe impl Send for Recorder`). `whisper.rs` resuelve la
  variabilidad ("qué modelo cargar") con un array de structs (`MODELS`, `whisper.rs:26-62`)
  y funciones libres, no con polimorfismo. Precedente claro para la decisión de diseño
  de más abajo.
- **UI**: `Drawer` es `"closed" | "files" | "transcript" | "setup"` (`App.tsx:61`). La
  ventana mide 472×240 solo cuando el drawer está `closed`; en cuanto se abre pasa a
  472×**700** (`WINDOW_CLOSED`/`WINDOW_OPEN`, `App.tsx:88-89`, resize en
  `App.tsx:252-258`). Hay bastante más espacio del que sugiere el enunciado — el drawer
  abierto es una superficie de 472×~660px útiles, no una tira de 240px.
  El drawer `"transcript"` (`App.tsx:994-1103`) ya tiene un sub-nav
  (`<button onClick={() => setDrawer("files")}>◀ FILES</button>`, `App.tsx:767`) y un pie
  con acciones (`REDO`, `COPY`, `App.tsx:1089-1100`). El drawer `"setup"` tiene secciones
  con el patrón `setup-section` / `setup-section-title` / `setup-row` (p.ej. modelos
  whisper, `App.tsx:917-982`), con botones de estado (`download`/`cancel`/`ready`,
  `App.tsx:958-976`) que sirven de plantilla directa para la config del proveedor.
  Colores ya definidos en `App.css`: `--accent-amber: #ffb84d` (`App.css:21`, usado para
  estados de aviso, `App.css:143-144`) y `--accent-red: #ff4040` (`App.css:20`, para
  error/peligro, `App.css:167-168`, `.setup-btn.danger`). No hace falta CSS nuevo, solo
  clases nuevas que reutilicen esas variables.
- **`ureq` 2.x con `tls`** (`Cargo.toml`) es bloqueante pero **sí soporta lectura
  incremental del body**: `Response::into_reader()` devuelve un `Read` que se puede
  envolver en `BufReader` y leer línea a línea mientras llegan bytes — es exactamente lo
  que ya hace `download_model_inner` con el buffer de descarga (`whisper.rs:211-249`),
  salvo que ahí se descartan los bytes; aquí se parsean como NDJSON/SSE. No hace falta
  ningún cliente async ni crate nueva para tener streaming real.
- **Sin permisos nuevos en `capabilities/default.json`**: las llamadas HTTP van desde
  Rust vía `ureq`, no desde JS vía `@tauri-apps/plugin-http`. El allowlist de
  capabilities solo gobierna APIs de plugin invocadas desde el frontend; una petición
  `ureq` hecha dentro de un comando Tauri no pasa por ahí. **No toca `default.json`.**

## 3. Diseño

### 3.1 Proveedores: enum + funciones libres, no `trait`

Descartado: `trait SummaryProvider { fn summarize(...) }` con `Box<dyn SummaryProvider>`.
Con dos variantes (Ollama, compatible-OpenAI) y cero precedente de traits en el
proyecto, un trait objeto añade una capa de indirección (vtable, `Box<dyn>`, lifetime
gymnastics con los closures de streaming) para resolver un `match` de dos ramas. El
propio `whisper.rs` resuelve un problema estructuralmente igual (varios "proveedores"
de modelo) con un array de datos + funciones libres.

Diseño elegido: un enum de configuración (dato, no comportamiento) y un pequeño
número de funciones libres en `summarize.rs` que hacen `match` internamente:

```rust
pub enum SummaryProviderKind { Ollama, OpenAiCompatible }

pub struct SummaryProviderConfig {
    pub kind: SummaryProviderKind,
    pub base_url: String,      // p.ej. "http://localhost:11434" o "https://api.groq.com/openai/v1"
    pub api_key: Option<String>,
    pub model: String,
}

// una función que sabe pedir chat con streaming a cualquiera de los dos backends,
// entregando cada delta de texto a `on_delta` y respetando `cancel`.
fn stream_chat(
    cfg: &SummaryProviderConfig,
    messages: &[ChatMessage],
    force_json: bool,
    on_delta: impl FnMut(&str),
    cancel: &AtomicBool,
) -> Result<String, String>;

fn is_local(cfg: &SummaryProviderConfig) -> bool; // ver 3.3
fn list_ollama_models(base_url: &str) -> Result<Vec<String>, String>; // GET /api/tags
fn test_connection(cfg: &SummaryProviderConfig) -> Result<ProviderTestResult, String>;
```

Si en el futuro aparece un tercer backend muy distinto (p.ej. algo con gRPC), se
revisita; con dos variantes HTTP+JSON esto es proporcional.

### 3.2 Detección de Ollama y degradado amable

`GET {base_url}/api/tags` (por defecto `http://localhost:11434/api/tags`) con
`timeout_connect` corto (~1.5 s): si conecta, la respuesta trae los modelos instalados
(`{"models":[{"name":"llama3.2:3b",...}]}`) — eso alimenta el desplegable de modelo en
el setup y sirve de "¿Ollama está corriendo?". Si falla la conexión (`ureq::Error::Transport`
con `ConnectionFailed`/timeout), **no es un error**: es el estado esperado cuando el
usuario no tiene Ollama. La UI debe mostrarlo como estado neutro, no como toast rojo:

> "Ollama no está corriendo en localhost:11434. [Instalar Ollama ↗](https://ollama.com)
> · [Reintentar]" — en la sección SUMMARY del drawer `setup`, con el mismo tono que la
> fila `models_dir` (`App.tsx:984-990`), no con `.toast-error`.

Si Ollama responde pero sin modelos instalados, el mensaje es "Ollama está corriendo
pero no tiene ningún modelo. Prueba `ollama pull llama3.2` en una terminal" — no se
lanza `ollama pull` desde la app (no hay necesidad de spawnear procesos del usuario
para esto; descargar un modelo LLM de propósito general es una decisión que el
usuario toma fuera de Rekk, a diferencia de los modelos whisper que sí gestiona la app
porque son parte del pipeline obligatorio).

### 3.3 Aviso de proveedor no-local

"Local" se define como: `kind == Ollama` **y** el host de `base_url` resuelve a
loopback (`localhost`, `127.0.0.1`, `::1`) — no basta con "es Ollama", porque Ollama
puede apuntarse a una IP remota; y no basta con "no es Ollama", porque LM Studio o
`llama.cpp --server` en `localhost:8080` con el modo compatible-OpenAI también son
locales y no deben disparar aviso.

```rust
fn is_local(cfg: &SummaryProviderConfig) -> bool {
    matches!(url::Host::parse(&cfg.base_url), Ok(h) if is_loopback_host(&h))
}
```

(`url` no está en `Cargo.toml`; parsear el host a mano con `str::split` sobre
`scheme://host:port` es suficiente y evita añadir una dependencia solo para esto —
lo hago explícito como decisión, no como descuido.)

Cuando `is_local(cfg) == false`, la UI muestra una franja persistente en color
`--accent-amber`, visible **antes** de pulsar "generar" y durante toda la generación,
del tipo: `⚠ enviando el transcript a api.groq.com — sale de tu máquina`. No es un
modal de confirmación de un solo uso: se mantiene mientras el proveedor no-local esté
activo, coherente con "nunca por defecto, nunca silencioso" del brief. El proveedor
por defecto de fábrica es siempre `Ollama` + `localhost:11434`; cambiar a
compatible-OpenAI es una acción explícita en el setup, nunca una consecuencia de otra
acción (p.ej. nunca "si Ollama no está, probamos la nube automáticamente" — eso sería
exactamente el degradado silencioso que el brief prohíbe).

### 3.4 Transporte: streaming sí, justificado por coste real

Alternativa descartada: esperar la respuesta completa con `agent.post(...).call()` y
un `Result<String>` bloqueante simple. Es la opción más simple de programar, pero con
un modelo local de 3-8B en CPU/Metal, un resumen de una reunión de 1h (varios chunks,
ver 3.5) son fácilmente 30-90s de silencio total en una ventana de 472px sin ningún
feedback — inaceptable para un producto que ya invirtió en eventos incrementales para
la transcripción (`transcript-segment`).

Streaming elegido, y su coste real es bajo porque el patrón ya existe: `download_model_inner`
(`whisper.rs:211-249`) ya lee el body de una respuesta `ureq` en un bucle con buffer,
comprobando un flag de cancelación en cada iteración y emitiendo eventos con throttling
por tiempo (`LAST_PROGRESS_EMIT`, `whisper.rs:236-248`). Adaptar eso a parsear
NDJSON (Ollama `/api/chat` con `"stream": true`, una línea JSON por chunk,
`{"message":{"content":"tok"},"done":false}` ... `{"done":true}`) o SSE
(`data: {...}\n\n`, terminado en `data: [DONE]`, formato OpenAI) es ~50-70 líneas
nuevas con la misma forma que ya hay en el fichero, no una reescritura arquitectónica.
Coste real: una función `stream_chat` con un `match` interno por `kind`, cada rama
un `BufReader::lines()` + `serde_json::from_str` por línea.

Ejecución: en un hilo dedicado vía `tauri::async_runtime::spawn_blocking`, exactamente
como `transcribe_recording` (`lib.rs:377-380`) — el propio comentario de esa línea
("whisper.cpp inference is heavy CPU/GPU work... Offload to a dedicated blocking
thread so events keep flowing") aplica palabra por palabra a una llamada HTTP
bloqueante de decenas de segundos.

Cancelación: mismo patrón que `DOWNLOAD_CANCEL`/`DOWNLOAD_IN_FLIGHT`
(`whisper.rs:125-126,167-181`). Nuevos estáticos `SUMMARY_CANCEL: AtomicBool` y
`SUMMARY_IN_FLIGHT: AtomicBool` en `summarize.rs`. El bucle de lectura de `stream_chat`
comprueba `SUMMARY_CANCEL` en cada línea leída (igual que `whisper.rs:218`); si está
activo, se dropea el reader (cierra el socket) y se devuelve `Err("Summary
cancelled")`. `cancel_summary` es tan trivial como `cancel_model_download`
(`lib.rs:409-411`): pone el flag a `true`.

Límites de tiempo: `timeout_connect` ~10s, `timeout_read` ~60s (es un timeout de
"sin nuevos bytes en N segundos", no de duración total — cada delta de un modelo
local llega bastante más rápido que eso salvo que el modelo esté literalmente
colgado) y un guardarraíl manual de duración total por chunk (~5 min) comprobado en
el propio bucle, para que un servidor colgado no deje `SUMMARY_IN_FLIGHT` en `true`
para siempre si el usuario no vuelve a mirar la app.

Nada de esto toca el hilo de audio: `spawn_blocking` usa el pool de hilos bloqueantes
de tokio, aislado del callback de `cpal` (que ya vive en su propio hilo de stream,
`lib.rs:184-211`) y del hilo principal de UI (proceso de renderer separado en Tauri).

### 3.5 Ventana de contexto: map-reduce con umbral, no siempre

Una reunión de 1h ronda 10k palabras (~13k tokens aprox. en es/en). Modelos locales
pequeños razonables en Ollama (`llama3.2:3b`, `qwen2.5:7b`, `phi3.5`) traen por defecto
un `num_ctx` de Ollama que a menudo es 2048-4096 salvo que se fije explícitamente vía
`options.num_ctx` en la petición — y subirlo mucho dispara el uso de RAM/VRAM en
máquinas ya limitadas (justo el público de "Ollama local por defecto"). Diseño:

- **Transcripciones cortas** (≤ ~3000 palabras del `.txt`/segments, ~20-25 min de
  reunión a ritmo normal): un único paso, un solo prompt con todo el transcript
  formateado. Fijamos `num_ctx: 6144` en la petición para dar margen sin ser
  agresivos con la RAM.
- **Transcripciones largas** (> 3000 palabras): map-reduce.
  - **Map**: se parte `segments[]` en ventanas contiguas apuntando a ~1200-1500
    palabras por trozo (≈ 6-9 min de habla a ritmo normal), cortando siempre en un
    límite de segmento (nunca a mitad de una frase transcrita) — se acumula
    `segments[i].text` hasta superar el umbral de palabras y se cierra el trozo en el
    `end` de ese segmento. Cada trozo se resume a un "digest" corto (prompt de 3.6).
  - **Reduce**: se concatenan los digests (con su rango de tiempo) más las `marks[]`
    (si existen) en un único prompt final que pide la salida estructurada (3.7).
  - Esto mantiene cada llamada al LLM dentro de un contexto modesto (el digest de un
    trozo de 1200 palabras es mucho más corto que el trozo en sí) y hace que el coste
    de cancelar a mitad sea bajo: se pierde como mucho el trozo en curso, no la hora
    entera.
- Alternativa descartada: chunking por número fijo de segmentos en vez de por
  palabras — los segmentos de whisper varían mucho en longitud (una palabra suelta o
  una frase larga), así que un chunking por conteo de segmentos da trozos de tamaño
  muy desigual. Por palabras es más predecible respecto al contexto real que se
  envía.
- Alternativa descartada: chunking por hablante (agrupar turnos de `me`/`them`) — con
  diálogo picado (turnos cortos y frecuentes, lo normal en una reunión) esto generaría
  demasiados trozos minúsculos. Se mantiene la atribución de hablante *dentro* de cada
  trozo (formateando cada línea como `[mm:ss] me: …` / `[mm:ss] them: …`), pero el
  corte de trozo es por tiempo/palabras, no por cambio de hablante.

### 3.6 Aprovechar `speaker` y `marks[]`

El transcript se formatea línea a línea como `[mm:ss] <etiqueta>: <texto>`, con
`<etiqueta>` = `"yo"`/`"me"` si `speaker == "me"`, `"interlocutor"`/`"them"` si
`speaker == "them"`, y sin prefijo si `speaker == null` (legacy o no atribuido) —
nunca hay que fingir que sabemos quién habló cuando el dato es `null`. Las `marks[]`
(plan 07, `{at_ms, label}`) se listan en el prompt reduce como momentos que el
propio usuario señaló como importantes durante la grabación, con su timestamp más
cercano al segmento; si `marks` viene vacío o el plan 07 no ha aterrizado todavía,
simplemente se omite esa sección del prompt (lista vacía ⇒ frase "ninguno").

### 3.7 Prompts literales

Se generan en el idioma detectado del sidecar (`language`, nunca `"auto"`: whisper ya
resuelve el idioma real antes de que este plan actúe). Dos idiomas cubiertos: `es`,
`en`; para cualquier otro valor de `language` se usa la plantilla en inglés como
fallback razonable (un LLM entiende instrucciones en inglés sobre texto en otro
idioma sin problema; lo que importa es que la salida narrativa herede el idioma del
transcript, cosa que se pide explícitamente en el propio prompt).

**Map (por trozo), español:**

```
Eres un asistente que resume fragmentos de transcripciones de reuniones grabadas.
"me" es la persona que grabó la reunión; "them" son los demás participantes.

Fragmento de la reunión ({inicio} a {fin}):
{líneas "[mm:ss] etiqueta: texto"}

Devuelve como máximo 6 viñetas con lo más relevante de este fragmento: decisiones
tomadas, datos concretos mencionados, y cualquier tarea o compromiso que alguien
asuma. Sintetiza, no copies el texto literal. Si el fragmento no tiene contenido
relevante, responde solo con: "- (sin contenido relevante)".
```

**Map (por trozo), inglés:**

```
You summarize fragments of recorded meeting transcripts. "me" is the person who
recorded the meeting; "them" are the other participants.

Meeting fragment ({start} to {end}):
{lines "[mm:ss] label: text"}

Return at most 6 bullet points with what matters in this fragment: decisions made,
concrete facts mentioned, and any task or commitment someone takes on. Synthesize,
do not copy text verbatim. If the fragment has nothing relevant, reply only with:
"- (nothing relevant)".
```

**Reduce (final) / paso único, español** — se envía con `format: "json"` en Ollama:

```
Eres un asistente que redacta el resumen final de una reunión grabada, a partir de
[resúmenes de fragmentos / el transcript completo]. Responde siempre en español.

{digests con su rango de tiempo, o el transcript completo formateado si es un
único paso}

Momentos que el usuario marcó manualmente como importantes durante la grabación:
{lista "mm:ss" o "ninguno"}.

Devuelve ÚNICAMENTE un objeto JSON válido, sin texto antes ni después, sin backticks
ni bloques de código, con exactamente esta forma:
{
  "narrative": "2 a 4 párrafos en prosa que resuman la reunión de principio a fin",
  "key_points": ["punto clave 1", "punto clave 2"],
  "action_items": [
    {"text": "qué hay que hacer", "owner": "me" | "them" | null, "due": null}
  ]
}
Si no hay action items, devuelve "action_items": []. No inventes información que no
esté en el texto.
```

**Reduce (final), inglés** — misma forma, "Always respond in English." y el mismo
esquema JSON con las claves en inglés (`narrative`, `key_points`, `action_items`,
`owner`, `due` se mantienen igual: son claves de datos, no texto traducible).

### 3.8 Forzado de JSON y fallback ante salida malformada

- Ollama: `"format": "json"` en el body de `/api/chat` — garantiza *sintaxis* JSON
  válida, no la forma exacta del esquema.
- Compatible-OpenAI: `"response_format": {"type": "json_object"}` si el backend lo
  soporta (OpenAI, Groq, OpenRouter sí; LM Studio y `llama.cpp --server` según
  versión). Se envía siempre igualmente: si el servidor no reconoce el campo, la
  mayoría de implementaciones compatibles lo ignoran sin romper la petición; si la
  rompe, cae al mismo camino de fallback que un JSON malformado.
- Parseo con fallback en cascada (nunca falla el comando entero, siempre persiste
  algo útil):
  1. `serde_json::from_str::<SummaryJson>` directo.
  2. Si falla: strip de ```` ```json ... ``` ```` o ```` ``` ... ``` ```` si el modelo
     envolvió el JSON en un bloque de código a pesar de la instrucción, reintentar (1).
  3. Si sigue fallando: parseo heurístico de markdown — se buscan cabeceras o líneas
     que casen con `/^#+\s*(resumen|summary|narrative)/i`,
     `/^#+\s*(puntos? clave|key points?)/i`,
     `/^#+\s*(acciones?|action items?|tareas?)/i` (case-insensitive) y se reparte el
     texto en las tres secciones; los `key_points`/`action_items` se extraen de líneas
     que empiecen por `-`, `*`, `•` o un número seguido de punto.
  4. Si tampoco hay estructura reconocible: todo el texto crudo va a `narrative`,
     `key_points: []`, `action_items: []`, y se marca `"parse_fallback": true` en el
     objeto persistido, para que la UI pueda mostrar un aviso discreto
     ("resumen sin estructurar — el modelo no devolvió el formato esperado") en vez de
     fingir que hubo éxito total.
- Es un comportamiento esperado con modelos locales pequeños, no una excepción: el
  plan asume que el camino 3-4 se ejercitará con cierta frecuencia en modelos de 1-3B
  y lo trata como un resultado válido, no como un error.

### 3.9 Plantillas editables por el usuario: no en v1

Recomiendo **no** en v1. Razones: (a) los prompts de 3.7 llevan cableado el forzado
de JSON con una forma exacta — dejar que el usuario edite libremente el prompt reduce
rompe fácilmente ese contrato y multiplica los casos de fallback de 3.8 sin que el
usuario entienda por qué; (b) una UI de edición de prompt con espacio decente necesita
más superficie de la que hay cómoda incluso en el drawer de 472×700; (c) no hay datos
todavía de qué falla realmente con modelos locales reales — mejor iterar los prompts
fijos primero y considerar exponerlos editables en una v2 si la telemetría manual
(quejas del propio autor probando) lo justifica.

### 3.10 Invalidación al re-transcribir

Decisión: **no se borra el resumen al re-transcribir, se marca obsoleto.** Borrarlo
sin más es una pérdida de trabajo silenciosa (el usuario pierde minutos de espera de
LLM sin previo aviso); mantenerlo tal cual sin avisar es peor (mostraría un resumen
que ya no corresponde a los segments actuales, contradiciendo la premisa de que el
resumen "sabe quién dijo qué"). Se añade un campo `stale: bool` al objeto `summary`
(ver esquema en 5.3). El componente cuyo trabajo es escribir los segments nuevos tras
una re-transcripción (dueño: plan 02, en el mismo punto donde hoy se escribe el
`.txt`, `whisper.rs:399-401`, más el sidecar cuando exista) debe, si el sidecar ya
tenía un `summary` no nulo, poner `summary.stale = true` en vez de tocar el resto del
objeto. **Esto es una dependencia explícita hacia plan 02**: si su plan no implementa
este flag, el resumen queda mostrando contenido desactualizado sin aviso, violando el
principio de "nunca silencioso". Lo señalo aquí para que plan 02 lo recoja; plan 06,
por su parte, escribe siempre `stale: false` cuando genera un resumen nuevo — nunca
depende de que otro código limpie el flag.

### 3.11 Config: nuevo módulo compartido, no dos silos

Como no existe persistencia alguna (2), propongo un único `config.rs` con un
`AppConfig` serializado a `~/Library/Application Support/io.dbr.rekk/config.json`
(hermano de `models/`, misma raíz que ya usa `models_dir()`, `whisper.rs:129-135`).
Contiene una sub-sección para whisper (`model`, `language` — hoy en memoria en
`App.tsx`, se podrían migrar aquí también, aunque eso es decisión del equipo, no
estrictamente de este plan) y una sub-sección `summary` con la config de proveedor
de 3.1. Se diseña con una clave por dominio (`whisper: {...}`, `summary: {...}`)
precisamente para que el plan 05, que según el encargo también necesita guardar
config, añada su propia clave en el mismo fichero en vez de inventar un segundo
mecanismo de persistencia. Alternativa descartada: `tauri-plugin-store` — añade una
dependencia y un plugin nuevo (con su entrada en `capabilities/default.json`, punto
que `00-CONTEXT.md` marca como fácil de olvidar) para resolver algo que
`serde_json::to_writer` + `fs::write` hace en un módulo de 40 líneas, coherente con
"sin base de datos, estado en el filesystem" que ya rige el resto del proyecto.

### 3.12 UI: split setup (config) / transcript (contenido)

- **Drawer `setup`**: nueva `setup-section` "SUMMARIZATION" bajo la de "WHISPER
  MODELS" (`App.tsx:917-982` como plantilla directa de estilo: filas con estado,
  botones `test connection`/`refresh models`). Contiene: selector de proveedor
  (Ollama / compatible-OpenAI), campo URL base, campo API key (input password,
  solo aplica al modo compatible-OpenAI), selector/desplegable de modelo (poblado por
  `list_ollama_models` cuando el proveedor es Ollama, texto libre cuando es
  compatible-OpenAI), botón "test connection" (`test_summary_provider`), y la franja
  de aviso de 3.3 cuando el proveedor activo no es local.
- **Drawer `transcript`**: se añade un sub-tab junto al `◀ FILES` existente
  (`App.tsx:765-772`): botones `TRANSCRIPT` / `SUMMARY` que alternan un nuevo estado
  `transcriptTab: "text" | "summary"` (no un `Drawer` nuevo — sigue siendo el mismo
  drawer, mismo tamaño de ventana). La vista `summary` muestra: narrativa (párrafos),
  `key_points` como lista con viñeta LCD (`·`), `action_items` como filas con la
  etiqueta de owner (`ME`/`THEM`/`—`), y en el pie (equivalente a `transcript-foot`,
  `App.tsx:1071-1101`) un botón `▶ GENERATE SUMMARY` (o `↻ REGENERATE` si ya existe
  uno, con aviso visual si `stale: true`) y `■ CANCEL` mientras está en curso, más el
  contador de progreso (`chunk i / N` durante el map, o un spinner simple durante el
  reduce/single-shot). Si `summary` es `null`: estado vacío con el botón de generar.
  Si el proveedor activo no es local, la franja de aviso de 3.3 se repite aquí también
  (no basta con verla una vez en setup — el brief pide "visible", y el momento en que
  más importa es justo antes de pulsar generar).

### 3.13 Disparo manual, nunca automático

Confirmado explícitamente: `generate_summary` solo se invoca desde el clic en
`▶ GENERATE SUMMARY` / `↻ REGENERATE`. No se llama desde el flujo de éxito de
`transcribe_recording`, no hay ningún listener de `transcript-done` que dispare un
resumen, no hay ajuste de "auto-resumir al terminar". Enviar audio/transcript a un
LLM — local o no — es siempre una acción explícita del usuario.

### 3.14 "Chatear con la grabación": no en v1

Evaluación breve: técnicamente no es difícil una vez existe 3.1-3.4 (proveedor,
streaming, cancelación) — sería otra función que envía el transcript + historial de
turnos como contexto en cada mensaje. Lo que no está resuelto y sí es caro: (a) una UI
de chat (lista de mensajes + input) no cabe con decoro en un drawer de 472px de ancho
sin degradar la estética LCD a algo que ya no es "handheld"; (b) no hay modelo de
persistencia de conversaciones (¿un `.json` más por grabación? ¿se pierde al cerrar?)
y el brief no lo pide para v1; (c) es la función "PRO" de Meetily — copiarla sin que
aporte algo distinto a Rekk no mueve la aguja frente a call.md, mientras que un buen
resumen local sí. Recomendación: **no diseñar para v1**; revisar en v2 una vez que el
pipeline de proveedor/streaming de este plan lleve tiempo en producción y se sepa qué
tan bien responden los modelos locales pequeños a contexto largo repetido turno a
turno (lo cual además reabre el problema de 3.5 en cada mensaje, no solo una vez).

## 4. Cambios por fichero

- **`src-tauri/Cargo.toml`**: sin dependencias nuevas. `ureq` ya cubre HTTP+streaming;
  parseo de host se hace a mano (3.3) para no añadir `url`; hash de invalidación (si
  se quisiera, ver 5.3) usa `std::collections::hash_map::DefaultHasher` en vez de
  `sha2`, para no justificar una crate nueva por algo que no necesita ser criptográfico
  (solo detectar "¿cambiaron los segments desde que generé este resumen?").
- **`src-tauri/src/config.rs`** (nuevo): `AppConfig`, `SummarySettings`,
  `SummaryProviderConfig`/`SummaryProviderKind` (serde), `config_path()`,
  `load_config() -> AppConfig`, `save_config(&AppConfig) -> Result<(), String>`.
  Defaults: `Ollama`, `http://localhost:11434`, modelo vacío hasta que el usuario elija
  uno de los detectados.
- **`src-tauri/src/summarize.rs`** (nuevo): `SummaryJson` (schema 5.3), chunking (3.5),
  construcción de prompts (3.6-3.7), `stream_chat` + parseo NDJSON/SSE (3.1, 3.4),
  parseo con fallback (3.8), estáticos `SUMMARY_CANCEL`/`SUMMARY_IN_FLIGHT`, función
  pública `run_summary(app, path, cfg) -> Result<(), String>` que orquesta
  map-reduce-o-single-shot, emite los eventos de 5.2 y escribe el sidecar (vía el
  helper del plan 02) al final.
- **`src-tauri/src/lib.rs`**: nuevos comandos Tauri (firmas en 5.1) añadidos al
  `invoke_handler` (lista actual en `lib.rs:963-985`); `mod config; mod summarize;`
  junto a los `mod` existentes.
- **`src/App.tsx`**: tipos `SummaryConfig`, `SummaryJson`, `ActionItem`; estado
  `summaryConfig`, `summary`, `summaryProgress`, `transcriptTab`; sub-nav
  `TRANSCRIPT`/`SUMMARY` en el drawer transcript (junto a `App.tsx:765-772`); nueva
  `setup-section` "SUMMARIZATION" (junto a `App.tsx:917-982`); listeners para los
  eventos de 5.2; funciones `generateSummary`, `cancelSummary`, `saveSummaryConfig`,
  `testSummaryProvider`, `refreshOllamaModels`.
- **`src/App.css`**: clases nuevas siguiendo la convención existente —
  `.summary-view`, `.summary-narrative`, `.summary-points`, `.summary-actions`,
  `.summary-action-row`, `.provider-warning` (usa `--accent-amber`), reutilizando el
  resto de variables LCD ya definidas (`App.css:5-21`). Sin variables nuevas.
- **`src-tauri/capabilities/default.json`**: sin cambios (justificado en 2).

## 5. Contratos

### 5.1 Comandos Tauri

```
get_summary_config() -> SummaryConfig
save_summary_config(config: SummaryConfig) -> Result<(), String>
test_summary_provider(config: SummaryConfig) -> Result<ProviderTestResult, String>
list_ollama_models(base_url: String) -> Result<Vec<String>, String>
generate_summary(path: String) -> Result<(), String>   // async, spawn_blocking por dentro
cancel_summary() -> Result<(), String>
```

`path` es la ruta del `.wav` (igual que `transcribe_recording`, `list_recordings`,
etc.); el sidecar se deriva con `.with_extension("json")`, igual que el `.txt` se
deriva hoy (`lib.rs:821,838,884`).

```ts
type SummaryConfig = {
  kind: "ollama" | "openai_compatible";
  base_url: string;
  api_key: string | null;
  model: string;
};
type ProviderTestResult = { ok: boolean; message: string; models?: string[] };
```

### 5.2 Eventos (Rust → JS), convención `summary-*` paralela a `transcript-*`

| Evento | Payload | Cuándo |
|---|---|---|
| `summary-started` | `{ path, provider: "ollama"|"openai_compatible", model, mode: "single"|"map_reduce", chunk_count }` | al empezar |
| `summary-chunk-progress` | `{ path, chunk_index, chunk_count }` | tras cada chunk del map |
| `summary-delta` | `{ path, stage: "map"|"reduce", text }` | por cada fragmento de texto que llega en streaming (texto incremental, no acumulado) |
| `summary-done` | `{ path, summary: SummaryJson }` | al terminar y persistir |
| `summary-error` | `{ path, message }` | fallo no recuperable (proveedor caído, cancelado, etc.) |

Todos con serde por defecto (snake_case), igual que el resto de structs de eventos
(`whisper.rs:74-103`) — sin `rename_all`, para no romper la convención que ya nota
`00-CONTEXT.md`.

### 5.3 Esquema `summary` en el sidecar

```jsonc
"summary": {
  "version": 1,
  "generated_at": "2026-08-11T11:05:00Z",   // RFC3339
  "provider": "ollama",                      // o "openai_compatible"
  "model": "llama3.2:3b",
  "language": "es",
  "narrative": "…",
  "key_points": ["…", "…"],
  "action_items": [
    { "text": "…", "owner": "me" | "them" | null, "due": null }
  ],
  "parse_fallback": false,   // true si se cayó al camino 3.8.4
  "stale": false             // true si hubo re-transcripción desde que se generó
}
```

`summary: null` (valor por defecto ya fijado en `00-CONTEXT.md:157`) significa "no
generado todavía". Este plan nunca escribe campos fuera de este objeto ni renombra los
ya fijados por el contrato compartido.

### 5.4 Config persistida

```jsonc
// ~/Library/Application Support/io.dbr.rekk/config.json
{
  "whisper": { "model": "small", "language": "es" },   // opcional migrar aquí, ver 3.11
  "summary": {
    "kind": "ollama",
    "base_url": "http://localhost:11434",
    "api_key": null,
    "model": "llama3.2:3b"
  }
}
```

## 6. Migración / compatibilidad

- **Grabaciones legacy sin `.json`** (solo `.wav`+`.txt`): `generate_summary` puede
  operar igualmente. Si no existe sidecar, se crea uno mínimo en el momento de generar
  el resumen: `version: 1`, `segments: [{ index: 0, start: 0, end: duration, speaker:
  null, text: <contenido íntegro del .txt> }]`, `marks: []`, y el `summary` recién
  generado. Esto es una construcción de emergencia local a este plan, **no** sustituye
  al trabajo de migración que le corresponda a plan 02 — si plan 02 ya migró el
  fichero antes de que el usuario pulse "generar resumen", este camino simplemente no
  se ejercita (el sidecar ya existe).
- **Grabaciones sin transcript en absoluto**: el botón `GENERATE SUMMARY` está
  deshabilitado (mismo criterio que ya usa `COPY`/`REDO`, `App.tsx:1092,1097`: sin
  `transcript` ni `segments.length`, no hay nada que resumir).
- **Re-transcripción de una grabación con resumen existente**: ver 3.10 (`stale`,
  dependencia hacia plan 02).
- **Cambio de proveedor/modelo entre una generación y otra**: no invalida resúmenes
  pasados por sí mismo (cambiar de modelo no vuelve `stale` un resumen ya bueno); solo
  la re-transcripción lo hace, porque solo eso cambia el input real.

## 7. Plan de verificación (manual, no hay tests en el repo)

1. **Sin Ollama corriendo**: abrir setup → sección SUMMARIZATION debe mostrar el
   estado neutro de 3.2, nunca un toast de error. Instalar y arrancar Ollama
   (`ollama serve` + `ollama pull llama3.2:3b`), pulsar refresh → el modelo aparece en
   el desplegable.
2. **Camino feliz, grabación corta** (<25 min): generar resumen, comprobar que llega
   `summary-started` con `mode: "single"`, texto en streaming vía `summary-delta`,
   `summary-done` con JSON bien formado, el sidecar en disco tiene el campo `summary`
   poblado y `stale: false`.
3. **Camino feliz, grabación larga** (>25 min, o forzar el umbral bajándolo
   temporalmente para probar): comprobar `mode: "map_reduce"`, `chunk_count` correcto,
   eventos `summary-chunk-progress` incrementando, resumen final coherente con las
   distintas partes de la grabación.
4. **Cancelación**: lanzar un resumen contra un modelo lento, pulsar `■ CANCEL` a
   mitad, comprobar que `summary-error` (o resolución silenciosa) llega en segundos,
   no arrastra el proceso colgado, y que un segundo intento inmediato después funciona
   (flag `SUMMARY_IN_FLIGHT` liberado correctamente).
5. **Ollama se cae a mitad de generación** (matar el proceso `ollama` manualmente):
   comprobar que la app no crashea, muestra `summary-error` legible, y el botón vuelve
   a estado "generar" (no se queda bloqueado en "generando…" para siempre).
6. **Proveedor no-local**: configurar un endpoint compatible-OpenAI (real o un stub
   local en otro puerto simulando ser remoto cambiando el host a algo no-loopback),
   comprobar que la franja de aviso amber aparece en setup y en el drawer transcript
   antes de generar, y se mantiene visible durante la generación.
7. **JSON malformado**: forzar el camino de fallback probando con un modelo muy
   pequeño (`tinyllama` o similar) que tienda a no respetar el esquema; confirmar que
   el resumen igual se persiste con `parse_fallback: true` y la UI lo señala sin
   fallar el comando completo.
8. **Grabación legacy** (mover un `.wav`+`.txt` de antes de este plan, o de antes del
   plan 02, al directorio de grabaciones): generar resumen, comprobar que se crea un
   sidecar mínimo válido y el resumen queda persistido correctamente.
9. **Re-transcripción**: con un resumen ya generado, pulsar `↻ REDO` en el transcript
   y confirmar que el comportamiento de `stale` (una vez plan 02 lo implemente) se
   refleja en la UI; documentar si en el momento de implementar plan 06 esto todavía
   no existe (ver riesgo below).
10. **`cargo build` / `npm run build`** limpios tras añadir `config.rs`/`summarize.rs`
    y los nuevos tipos de `App.tsx` — no hay CI de tests, pero sí de build/release
    (`00-CONTEXT.md`), así que un `tsc` roto o un `cargo check` roto bloquean el release.

## 8. Riesgos y estimación

**Riesgos:**
- **Dependencia dura de plan 02**: sin un sidecar `.json` (o al menos un módulo de
  lectura/escritura de esa forma) plan 06 no tiene dónde persistir `summary`. Si el
  orden de implementación real no respeta esto, plan 06 debe escribir un sidecar
  propio mínimo ad-hoc (6), duplicando trabajo que plan 02 hará "bien" después —
  aceptable como parche temporal, no como diseño final.
- **`stale` en re-transcripción depende de que plan 02 lo implemente** (3.10); si no
  lo hace, un resumen puede quedar mostrando contenido de una transcripción antigua
  sin aviso, lo cual viola el principio local-first/transparencia del brief en su
  vertiente de "no engañar al usuario", aunque no en la de "no mandar datos fuera".
- **Calidad de JSON con modelos muy pequeños** (1-3B) puede ser baja incluso con
  `format: "json"` — el fallback de 3.8 acota el daño (nunca falla el comando) pero no
  garantiza una experiencia pulida; puede requerir iterar los prompts tras probar con
  modelos reales.
- **`num_ctx` real de cada modelo instalado en Ollama no es descubrible de forma
  fiable vía API** (Ollama no siempre expone el contexto máximo real del modelo
  instalado por `/api/tags`; hay que consultarlo con `/api/show` por modelo, que sí
  devuelve `parameters`/`num_ctx` del Modelfile en muchos casos, pero no es 100%
  consistente entre todas las variantes de modelos de la librería). El plan asume
  umbrales conservadores fijos (3.5) en vez de descubrir dinámicamente el límite real,
  precisamente para no depender de esa API poco fiable; si en la práctica un modelo
  concreto trunca antes de esos umbrales, el usuario lo verá como un resumen pobre en
  vez de un error explícito — merece revisión empírica temprana.
- **Definición de "local" por host loopback** (3.3) no cubre el caso de una IP de LAN
  (p.ej. otro Mac de la misma red corriendo Ollama) — eso técnicamente sale de la
  máquina aunque sea una red de confianza. Se documenta como decisión consciente: tratar
  cualquier no-loopback como "no local" y avisar, aceptando que algún usuario avanzado
  con Ollama en otra máquina de su LAN vea un aviso "de más" — más seguro que
  suavizarlo y arriesgarse a un caso real de fuga de datos sin aviso.

**Estimación: L.** Toca dos ficheros Rust nuevos con lógica no trivial (streaming
HTTP con dos formatos de framing, chunking, parseo con fallback en cascada), un
módulo de config nuevo, y una superficie de UI apreciable (dos secciones nuevas en el
drawer, un sub-tab, eventos de progreso) — comparable en tamaño a lo que hoy ocupan
whisper.rs + su UI asociada, con la complejidad añadida de depender de un servicio
externo (Ollama) cuyo comportamiento de fallo hay que cubrir con cuidado (2, 3.2).
