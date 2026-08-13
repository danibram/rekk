# 03 — Exportar a Markdown, SRT y WebVTT

> **Estado: implementado.** `src-tauri/src/export.rs` (nuevo), comando
> `export_transcript` registrado en `lib.rs`, botones MD/SRT/VTT en `App.tsx`.
> 16 tests unitarios en `export.rs`. Pendiente verificación manual (abrir los
> ficheros exportados en Obsidian/VLC, captura de pantalla del layout real).
>
> Desviaciones respecto a lo planificado:
> - **Ubicación de los botones**: en `.transcript-foot .t-actions` (junto a REDO/COPY),
>   no en `.transcript-meta` junto a las píldoras de idioma como sugería §3.6. Esa fila
>   ya aloja duración/modelo/idioma/M-T/idioma-detectado; `.t-actions` reutiliza el mismo
>   estilo de botón que REDO/COPY y tenía margen de sobra, sin el riesgo de ancho que el
>   propio plan señalaba en §8 como no verificado. Un separador visual (`.t-actions-sep`)
>   distingue el grupo de navegación del de exportación.
> - **Disponibilidad de SRT/VTT no depende solo de `RecordingEntry.has_sidecar`**: justo
>   después de grabar y transcribir (antes de abrir el fichero desde la lista), no existe
>   ningún `RecordingEntry` todavía — `activeFile` sigue `null` en ese flujo (ver
>   `stopRec`/`runTranscribe` en `App.tsx`). Se añadió un estado `hasSidecar` derivado de
>   `TranscriptResult.doc_path` (tras transcribir) o de `RecordingEntry.has_sidecar` (tras
>   abrir un fichero de la lista), en vez de asumir que `activeFile` siempre existe.
> - **El toast de éxito sí copia el contenido exportado al portapapeles** (la opción que
>   el plan dejaba como alternativa en §3.5/§4), en vez de dejarlo para un botón aparte:
>   es un efecto secundario de un clic explícito en "exportar", y evita un comando/
>   plugin adicional solo para esa acción. Un fallo de portapapeles no marca el export
>   como fallido (el fichero en disco es la fuente de verdad).
> - El toast ahora soporta un botón "↗ revelar" opcional (`revealPath`), añadido para dar
>   la salida a Finder que pide §3.6 sin depender de una vista adicional.

## 1. Objetivo

Exportar una grabación transcrita a Markdown, SRT y WebVTT a partir del sidecar `.json`
del plan 02, con degradado a Markdown-sin-timestamps para grabaciones legacy.

## 2. Estado actual

- No existe ningún comando ni UI de exportación hoy. `list_recordings`,
  `read_transcript`, `reveal_recording`, `delete_recording` (`lib.rs:785-889`) son toda
  la superficie de comandos sobre ficheros de grabación.
- El plugin `dialog` de Tauri **no está instalado**: `Cargo.toml` (líneas 24-42) no lo
  lista, `package.json` (líneas 20-24) tampoco tiene `@tauri-apps/plugin-dialog`, y
  `capabilities/default.json` no tiene permisos `dialog:*`. Si este plan opta por un
  diálogo de guardado nativo, hay que instalar las tres piezas (ver 3.4).
- El sidecar (`TranscriptDoc`, plan 02) es la fuente de datos: `segments[].{start,
  end, speaker, text}`, metadatos de cabecera (`model`, `language`, `duration_ms`,
  `created_at`), y opcionalmente `marks` (plan 07) / `summary` (plan 06). Sin el plan
  02 aplicado, solo existe el `.txt` plano (`read_transcript`, `lib.rs:836-843`) sin
  timestamps ni hablante.
- Ventana: cerrada 472×240, abierta con drawer 472×700 (`App.tsx:88-89`, no 472×240
  como sugiere una lectura superficial de `00-CONTEXT.md` — el drawer ya reserva
  espacio vertical considerable, así que añadir un grupo de botones de exportación en
  la cabecera del drawer de transcripción es viable sin ensanchar la ventana).
- El drawer de transcripción actual (`App.tsx:994-1050`, `.transcript-meta`,
  `App.tsx:996-1022`) ya tiene una fila de metadatos con las píldoras de idioma; es el
  lugar natural para añadir acciones de exportación sin crear una vista nueva.

## 3. Diseño

### 3.1 Formato Markdown (plantilla completa)

Pensado para caer bien en Obsidian: front-matter YAML (que Obsidian indexa como
propiedades de nota), encabezados estándar, y una lista de líneas con timestamp en
formato `[mm:ss]` (enlazable a texto, sin sintaxis exótica que Obsidian no renderice).

```markdown
---
title: rek-20260811-103000
recorded_at: 2026-08-11T10:30:00Z
duration: 00:30:34
model: small
language: es
speakers: [me, them]
tags: [rekk, transcript]
---

# rek-20260811-103000

**Duración:** 00:30:34 · **Modelo:** small · **Idioma:** es

## Resumen

> (sección omitida si `summary` es `null` en el sidecar — plan 06)
>
> Texto del resumen generado.

## Marcas

(sección omitida si `marks` está vacío — plan 07)

- `07:01` —  (sin etiqueta)
- `18:42` — decisión: cambiar de proveedor

## Transcripción

**[00:12]** **me:** Buenos días, ¿empezamos con el repaso del sprint?

**[00:15]** **them:** Sí, dame un segundo que comparto la pantalla.

**[00:41]** **me:** Perfecto, ya la veo.
```

Reglas de la plantilla:

- Front-matter: `title` es el nombre de fichero sin extensión; `speakers` es
  `["me","them"]` si hay al menos un segmento de cada uno, `[]` si todos son `null`
  (legacy o transcripción sin atribución).
- Cabecera legible bajo el `H1`: duración formateada `HH:MM:SS` desde `duration_ms`.
- Sección **Resumen**: solo si `summary` no es `null` (dueño: plan 06); se omite
  entera, no se deja un encabezado vacío.
- Sección **Marcas**: solo si `marks` no está vacío (dueño: plan 07); timestamp
  `mm:ss` desde `at_ms`, `label` si existe o cadena vacía tras el em-dash.
- Sección **Transcripción**: una línea en negrita por segmento, `**[mm:ss]**` seguido
  de `**speaker:**` **solo si `speaker` no es `null`** (legacy/mono: se omite el
  prefijo de hablante, queda `**[mm:ss]** Texto…`). Timestamps con `mm:ss` porque a
  nivel de nota de reunión no aporta precisión de horas para grabaciones de menos de
  ~100 minutos; si `duration_ms` supera 1 h se usa `H:MM:SS` para esa exportación
  completa (formato consistente dentro de un mismo documento, decidido por la duración
  total, no por segmento).

**Alternativa descartada — tabla Markdown para la transcripción:** las tablas de
Obsidian no envuelven bien texto largo y whisper produce segmentos de longitud muy
variable; una tabla con celdas de texto libre de varias líneas es ilegible en el
editor de Obsidian en modo texto plano. Se descarta a favor de párrafos en negrita.

**Alternativa descartada — callouts de Obsidian (`> [!note]`) para las marcas:**
sintaxis específica de Obsidian que no degrada bien si el fichero se abre en otro
editor Markdown; una lista simple es portable y suficiente. Se descarta.

### 3.2 SRT y WebVTT

**Numeración**: secuencial desde 1, sin huecos, en el mismo orden que `segments` en el
sidecar (que ya viene fusionado y ordenado por `start` tras el plan 01).

**Timestamps**:
- SRT: `HH:MM:SS,mmm --> HH:MM:SS,mmm` (coma para los milisegundos, es el estándar SRT).
- WebVTT: `HH:MM:SS.mmm --> HH:MM:SS.mmm` (punto, y cabecera obligatoria `WEBVTT` como
  primera línea del fichero, línea en blanco antes del primer cue).

**Codificación del hablante**: se evalúa `<v>` de WebVTT (soporte nativo del estándar
para "voice tag", pensado exactamente para esto) frente a un prefijo de texto:

- **WebVTT**: usar `<v Me>` / `<v Them>` es lo idiomático — la spec WebVTT define
  `<v [nombre]>texto</v>` precisamente para diarización, y reproductores/lectores que
  lo soportan pueden estilizarlo o filtrarlo. **Decisión: usar `<v>` en VTT.**
- **SRT**: el formato SRT no tiene concepto de hablante en el estándar; el uso extendido
  de facto (Netflix, herramientas de subtitulado) es un prefijo de guion:
  `- [me] Buenos días` en la primera línea del cue. **Decisión: prefijo `- [me]` / `-
  [them]` en SRT**, y sin prefijo si `speaker` es `null` (para no imprimir `- [null]`
  ni inventar una etiqueta que whisper no dio).

```srt
1
00:00:12,340 --> 00:00:15,020
- [me] Buenos días, ¿empezamos con el repaso del sprint?

2
00:00:15,500 --> 00:00:18,900
- [them] Sí, dame un segundo que comparto la pantalla.
```

```vtt
WEBVTT

1
00:00:12.340 --> 00:00:15.020
<v Me>Buenos días, ¿empezamos con el repaso del sprint?</v>

2
00:00:15.500 --> 00:00:18.900
<v Them>Sí, dame un segundo que comparto la pantalla.</v>
```

**Segmentos solapados de los dos canales** (caso real tras el plan 01, 01-§3.8): SRT y
VTT permiten cues con rangos de tiempo superpuestos sin ambigüedad de formato —
simplemente se listan como dos entradas consecutivas con sus propios timestamps, igual
que ya se decidió para el JSON. No se recorta ni se fusiona texto. La única
consideración es que la mayoría de reproductores de vídeo muestran cues superpuestos
apilados o reemplazándose según su implementación — es una limitación del formato/
reproductor, no algo que este plan pueda resolver a nivel de fichero; se documenta en
la UI (ver 3.6) para que el usuario no lo interprete como un bug de exportación.

**Alternativa descartada — fusionar segmentos solapados en un único cue con ambos
hablantes:** requeriría decidir un orden de lectura arbitrario dentro del mismo cue
(¿quién va primero si hablan a la vez?) y ningún reproductor de subtítulos soporta bien
"dos líneas de dos hablantes distintos mostradas simultáneamente con estilos
distintos" de forma universal. Se descarta a favor de cues separados.

### 3.3 Segmentos largos: ¿se parten?

whisper puede producir segmentos de 10-15+ segundos de texto continuo (una frase larga
sin pausas detectadas), por encima de la práctica común de subtitulado (~7 s, ~40
caracteres por línea). **Decisión: no partir segmentos en este plan.** Justificación:

- Partir un segmento exige inventar un punto de corte temporal dentro de él sin datos
  de alineación palabra-por-palabra — whisper-rs aquí no usa token timestamps
  (`00-CONTEXT.md:85`, confirmado: `FullParams` no llama a
  `set_token_timestamps`/similar), así que cualquier corte sería una interpolación
  lineal por caracteres, no un corte real en una pausa de habla. El resultado sería un
  subtítulo que corta a mitad de palabra en el tiempo equivocado.
- El caso de uso principal (exportar una transcripción de reunión a Markdown/SRT/VTT
  para archivo o repaso, no para publicar vídeo con subtítulos profesionales) tolera
  cues largos sin problema práctico.
- Se documenta como limitación conocida en la UI de exportación (tooltip o nota) en vez
  de resolverse con una heurística de corte que sería, en el mejor caso, aproximada.

**Alternativa descartada (y la única forma correcta de resolverlo de verdad):**
activar token timestamps en whisper-rs (`FullParams::set_token_timestamps(true)`) y
usar los timestamps por palabra para partir segmentos largos en puntos reales de
pausa. Es la mejora natural si el caso de uso "subtítulos para vídeo" se vuelve
prioritario, pero es un cambio en el pipeline de inferencia del plan 01 (o un plan
aparte), no algo que este plan de exportación pueda resolver leyendo solo el sidecar
ya escrito. Se señala como dependencia futura, no se implementa aquí.

### 3.4 Dónde escribe: junto al `.wav`, sin diálogo nuevo

**Decisión: escribir junto al `.wav`** (`<nombre>.md`, `<nombre>.srt`, `<nombre>.vtt`,
misma convención que `.txt`/`.json`), **sin instalar el plugin `dialog`.**
Justificación: el proyecto ya tiene un flujo establecido para "sacar" ficheros al
usuario sin diálogo — `reveal_recording` (`lib.rs:857-872`) abre Finder con `open -R`
sobre el fichero. Reusar ese mismo patrón para el export (escribir el fichero al lado
del `.wav` y ofrecer un botón "revelar" o abrir directamente Finder tras exportar) evita
tres pasos de instalación (Cargo.toml + npm + `default.json`, ver más abajo) para un
caso de uso que el patrón existente ya cubre razonablemente bien: el usuario ya sabe
dónde están sus grabaciones (`open_recordings_dir`, `lib.rs:845-854`) y no necesita
elegir una ruta distinta cada vez para un fichero de acompañamiento.

**Si en el futuro se decide sí instalar `dialog`** (p. ej. porque el usuario quiere
exportar a una carpeta de Obsidian distinta de la de grabaciones), los tres pasos según
`00-CONTEXT.md:113-116` serían:
1. `Cargo.toml`: añadir `tauri-plugin-dialog = "2"` a `[dependencies]` y
   `.plugin(tauri_plugin_dialog::init())` en el builder de `run()` (`lib.rs:961-963`).
2. `package.json`: añadir `"@tauri-apps/plugin-dialog": "^2"`.
3. `capabilities/default.json`: añadir permisos `dialog:allow-save` (o `dialog:default`
   si se necesita también `open`) al array de `permissions` (`default.json:6-15`).

Se deja documentado pero **no se recomienda para este plan**; es la alternativa
descartada, con su coste de instalación explícito tal como pide el encargo.

### 3.5 Comandos Tauri

```rust
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ExportFormat { Markdown, Srt, Vtt }

#[tauri::command]
fn export_transcript(path: String, format: ExportFormat) -> Result<String, String>
```

- `path`: ruta al `.wav` (misma convención que el resto de comandos de fichero).
- Devuelve la ruta del fichero exportado (`String`) para que el frontend pueda ofrecer
  "revelar en Finder" inmediatamente.
- Errores: sidecar ausente **y** `.txt` ausente ⇒ `Err("No transcript available")`;
  sidecar ausente pero `.txt` presente y `format == Markdown` ⇒ éxito con degradado
  (3.7); sidecar ausente y `format` es `Srt`/`Vtt` ⇒
  `Err("Timestamps required for SRT/VTT export; this recording has no sidecar — re-transcribe it first")`,
  mensaje pensado para mostrarse literal en la UI, no solo en logs.
- Internamente reutiliza `read_transcript_doc` (plan 02) para obtener el `TranscriptDoc`
  y delega en tres funciones puras de formateo (`render_markdown`, `render_srt`,
  `render_vtt`) que reciben `&TranscriptDoc` y devuelven `String` — separación limpia
  entre "obtener datos" y "formatear", facilita añadir un cuarto formato después sin
  tocar la lógica de lectura.

Comando adicional para copiar al portapapeles sin escribir fichero:

```rust
#[tauri::command]
fn export_transcript_to_clipboard(path: String, format: ExportFormat) -> Result<(), String>
```

Requiere el plugin `clipboard-manager` de Tauri (tampoco instalado hoy — mismo proceso
de tres pasos que `dialog`, ver 3.4). **Alternativa recomendada y más simple: no crear
un comando de portapapeles en Rust.** El comando `export_transcript` ya devuelve el
contenido formateado como `String` en `Ok(...)` (ver contrato revisado en 5.1) y el
frontend usa la API estándar del navegador `navigator.clipboard.writeText(...)`
(disponible en el webview de Tauri sin plugin adicional, ya que no requiere permisos de
sistema como sí exige la API dedicada de Tauri para portapapeles global). Esto evita
instalar una dependencia nueva solo para una operación que el webview ya soporta de
forma nativa dentro del contexto de la propia app.

### 3.6 UI en el drawer de ficheros/transcripción

En `.transcript-meta` (`App.tsx:996-1022`), junto a las píldoras de idioma, se añade un
grupo compacto de tres botones de una letra/icono (`MD` / `SRT` / `VTT`), reusando la
clase visual `head-btn` ya existente (`App.tsx:786-793`, usada hoy para "REVEAL ↗") en
vez de introducir un componente nuevo. Al pulsar: se llama `export_transcript`, se
muestra un toast (patrón ya existente, `pushToast`, visto en `App.tsx:210`) con el
resultado, y se ofrece un botón "revelar ↗" en el propio toast o inmediatamente al lado
para abrir Finder sobre el fichero recién creado. Si el formato es SRT/VTT y no hay
sidecar, los botones correspondientes aparecen deshabilitados con `title` explicando por
qué ("requiere re-transcribir con timestamps") en vez de fallar tras el clic — mejor
feedback que un toast de error reactivo.

No se ensancha el drawer ni la ventana: tres botones de ancho fijo caben en la fila de
metadatos existente, que ya tiene espacio libre a la derecha de las píldoras de idioma
en el layout actual (confirmado visualmente por la estructura flex implícita en
`.transcript-meta`, aunque no se ha leído `App.css` completo para confirmar el ancho
exacto disponible — riesgo señalado en la sección 8, a validar con una captura de
pantalla real antes de cerrar el diseño visual).

### 3.7 Legacy sin sidecar: degradado explícito

- **Markdown**: posible siempre que exista un `.txt` (con o sin sidecar). Sin sidecar,
  la plantilla de 3.1 se reduce a: front-matter con solo `title` (sin `duration`,
  `model`, `language`, `speakers` — omitidos, no rellenados con `null` visible), sin
  secciones de Resumen/Marcas (no existen sin sidecar), y la sección Transcripción
  usando las líneas del `.txt` numeradas sin timestamp real (mismo criterio que ya usa
  el frontend hoy para el fallback de `.txt`, `App.tsx:1041-1048`: índice de línea
  como pseudo-marcador, no un tiempo).
- **SRT/VTT**: **no es posible** sin timestamps reales — se rechaza explícitamente
  (ver el `Err` de 3.5) en vez de inventar tiempos falsos a partir del recuento de
  líneas, que sería peor que no exportar (un SRT con tiempos ficticios es
  indistinguible de uno real hasta que se reproduce y se nota el desajuste).
- **Comunicación en la UI**: los botones `SRT`/`VTT` se deshabilitan (3.6) cuando
  `activeFile` no tiene sidecar — se calcula igual que hoy se calcula
  `has_transcript` (plan 02, `RecordingEntry.has_sidecar`), sin necesidad de una
  llamada adicional al backend solo para decidir el estado del botón.

## 4. Cambios por fichero

- **`src-tauri/src/lib.rs`** (o un nuevo módulo `src-tauri/src/export.rs`, más limpio
  dado que introduce tres formateadores nuevos — se recomienda el módulo aparte para no
  seguir engordando `lib.rs`, que ya tiene ~988 líneas):
  - `enum ExportFormat`.
  - `render_markdown` / `render_srt` / `render_vtt` (funciones puras sobre
    `&whisper::TranscriptDoc`).
  - Comando `export_transcript(path, format) -> Result<ExportResult, String>` (ver 5.1
    para el struct de retorno revisado).
  - Registrar en `invoke_handler` (`lib.rs:963-985`).
- **`src/App.tsx`**:
  - Tipo `ExportFormat` espejo (`"markdown" | "srt" | "vtt"`).
  - Botones de exportación en `.transcript-meta` (3.6), estado disabled derivado de
    `activeFile?.has_sidecar` (plan 02).
  - Función `exportTranscript(format)` que llama al comando, muestra toast, ofrece
    revelar, y opcionalmente copia al portapapeles con `navigator.clipboard.writeText`
    sobre el `content` devuelto.
- **Sin cambios en `Cargo.toml` / `package.json` / `capabilities/default.json`** bajo la
  decisión de 3.4 (no se instala `dialog` ni `clipboard-manager`).

## 5. Contratos

### 5.1 Comando `export_transcript`

```rust
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ExportFormat { Markdown, Srt, Vtt }

#[derive(Serialize)]
struct ExportResult {
    file_path: String,   // ruta del fichero escrito junto al .wav
    content: String,     // mismo contenido, para portapapeles sin releer el fichero
    degraded: bool,       // true si se exportó Markdown sin sidecar (3.7)
}

#[tauri::command]
fn export_transcript(path: String, format: ExportFormat) -> Result<ExportResult, String>
```

Extensión de fichero derivada del formato: `.md`, `.srt`, `.vtt` respectivamente, vía
`audio_path.with_extension(...)`, mismo patrón que `.txt`/`.json`.

### 5.2 Nombres de fichero de salida

`<nombre>.md`, `<nombre>.srt`, `<nombre>.vtt`, hermanos del `.wav` — no se sobrescriben
entre sí (extensiones distintas) y una exportación repetida del mismo formato
sobrescribe el fichero anterior sin advertencia (comportamiento esperable de un export,
no de un dato acumulativo como el sidecar).

## 6. Migración / compatibilidad

- Grabaciones con sidecar completo: los tres formatos disponibles sin restricciones.
- Grabaciones con `.txt` pero sin sidecar (legacy, o transcritas con un backend
  anterior a este plan): solo Markdown, degradado según 3.7; SRT/VTT rechazados con
  mensaje explícito.
- Grabaciones sin `.txt` ni sidecar (nunca transcritas): los tres formatos rechazados
  con `Err("No transcript available")`.
- No hay migración de datos: este plan es puramente de lectura sobre artefactos ya
  definidos por los planes 01/02; no persiste nada nuevo en el sidecar.

## 7. Plan de verificación

1. Exportar Markdown/SRT/VTT de una grabación con sidecar completo (con `speaker`,
   `marks` y `summary` poblados a mano si los planes 06/07 no están implementados
   todavía) y abrir cada fichero con un visor apropiado (Obsidian para `.md`, VLC o
   `ffplay` con el `.wav`+`.srt`/`.vtt` para validar sincronía real de subtítulos).
2. Confirmar visualmente en VLC que los timestamps de SRT/VTT coinciden con lo que se
   oye (offset de unos pocos segundos de la grabación real).
3. Provocar un solapamiento real (dos segmentos con rangos de tiempo cruzados) y
   confirmar que el SRT/VTT resultante son válidos sintácticamente (parseables por VLC
   sin error) aunque se solapen.
4. Exportar Markdown de una grabación legacy (solo `.txt`) y confirmar el degradado:
   front-matter mínimo, sin secciones de Resumen/Marcas, sin timestamps reales.
5. Intentar exportar SRT/VTT de esa misma grabación legacy desde la UI y confirmar que
   los botones aparecen deshabilitados con el tooltip explicativo, y que si se fuerza la
   llamada al comando de todos modos (vía devtools) devuelve el `Err` esperado, no un
   fichero con tiempos inventados.
6. Copiar al portapapeles el resultado de una exportación y pegarlo en otra app para
   confirmar que el contenido coincide con el fichero escrito.
7. Confirmar que exportar dos veces el mismo formato sobrescribe sin crear duplicados
   (`<nombre> (1).md`, etc.).
8. Captura de pantalla real del drawer de transcripción con los tres botones nuevos
   para confirmar que no rompen el layout a 472×700 antes de cerrar el diseño visual
   (riesgo señalado en 3.6/8).

## 8. Riesgos y estimación

- **Riesgo medio, señalado explícitamente**: el ancho disponible en `.transcript-meta`
  para tres botones nuevos no se ha verificado contra `App.css` completo (deliberadamente
  no leído por completo según las restricciones de este encargo); si no cabe en una
  fila, la alternativa es un menú desplegable de un solo botón "EXPORT ▾" que abra las
  tres opciones, manteniendo el mismo principio de no ensanchar la ventana.
- **Riesgo bajo**: la decisión de no partir segmentos largos (3.3) puede decepcionar a
  quien quiera subtítulos de calidad "broadcast"; está documentado como limitación
  conocida con ruta de mejora futura (token timestamps), no como omisión silenciosa.
- **Riesgo bajo**: `<v>` en WebVTT depende de que el consumidor final (reproductor)
  soporte voice tags para que el hablante se vea; en reproductores que lo ignoran, el
  texto se muestra igual, solo sin distinción visual de hablante — degradado aceptable.
- **Estimación**: **S** (tres formateadores puros + un comando + botones en UI
  existente), asumiendo que el plan 02 ya expone `read_transcript_doc`. Si se
  implementa antes del plan 02, la estimación sube a **M** porque habría que leer el
  `.txt` y reconstruir un `TranscriptDoc` parcial ad-hoc solo para este plan.
