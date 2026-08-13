# 02 — Sidecar `.json` de transcripción

> **Estado: implementado**, junto con el plan 01. Tests en `whisper.rs`, incluida la
> invariante de que re-transcribir preserva `marks` y `summary`.
>
> Desviaciones respecto a lo planificado:
> - `marks` y `summary` se tipan como `serde_json::Value` en vez de structs concretos.
>   Los planes 06 y 07 son sus dueños y aún no existen; así se preservan verbatim sin
>   que este módulo tenga que conocer su forma.
> - `TranscriptSummary` (el struct de cabecera para `list_recordings`) se quedó en
>   `model` + `language`, que es lo único que `RecordingEntry` expone. `duration_ms`
>   sigue viniendo del header del WAV, como fijaba §3.5.
> - El plan preveía limpiar `.tmp` huérfanos al listar; se hace en `delete_recording`,
>   pero **no** hay barrido al arrancar. Pendiente si aparecen en la práctica.

## 1. Objetivo

Persistir en disco, junto al `.wav`, un sidecar `.json` estructurado (timestamps,
hablante, metadatos) que hoy se calcula y se emite por evento pero se descarta al
escribir.

## 2. Estado actual

- `transcribe` (`whisper.rs:284-418`) calcula `start`/`end` por segmento en el callback
  (`whisper.rs:342-359`, centisegundos → segundos) y los **emite** vía
  `transcript-segment`, pero solo acumula el **texto** en `segments_buf: Arc<Mutex<Vec<String>>>`
  (`whisper.rs:334`, `b.push(text)` en `whisper.rs:357`). Al terminar, `full_lines.join("\n")`
  se escribe a `path.with_extension("txt")` (`whisper.rs:398-401`) — los timestamps y
  cualquier atribución de hablante (plan 01) se pierden en el momento de escribir a
  disco, solo sobrevivieron mientras duró la sesión de eventos en el frontend.
- No existe ningún fichero `.json` hoy. El layout en disco es `<nombre>.wav` +
  `<nombre>.txt` (`00-CONTEXT.md:91-99`), y toda la convención de comandos
  (`list_recordings`, `read_transcript`, `delete_recording`, `reveal_recording`) asume
  solo esos dos ficheros.
- `RecordingEntry` (`lib.rs:774-782`) solo expone `has_transcript: bool`, calculado con
  `txt_path.exists()` (`lib.rs:828`) — un simple check de existencia, sin abrir el
  fichero. `list_recordings` (`lib.rs:785-833`) sí abre cada `.wav` con
  `hound::WavReader::open` para calcular `duration_ms` (`lib.rs:809-820`), así que ya
  paga el coste de abrir 200 ficheros WAV (headers, no todo el audio) en cada listado —
  es el precedente a respetar para el sidecar: abrir el `.wav` es aceptable (solo lee
  cabecera), abrir 200 `.json` completos para listar no lo es.
- `read_transcript(path) -> Result<String, String>` (`lib.rs:836-843`) lee el `.txt`
  plano y devuelve `""` si no existe (degradado silencioso, no error) — es el patrón a
  replicar para el sidecar ausente.
- `delete_recording` (`lib.rs:875-889`) borra `.wav` y `.txt` (`with_extension("txt")`,
  `lib.rs:884-887`); `reveal_recording` (`lib.rs:857-872`) solo abre Finder sobre el
  `.wav`, no toca el `.txt` — no hay lógica que enumerar ahí, revela el contenedor.
- El plan 01 (dueño de la atribución) amplía `TranscriptSegment` con `speaker` y
  `TranscriptResult` con `segments: Vec<TranscriptSegment>` ya fusionados — este plan
  consume exactamente esa lista para poblar `segments` del sidecar.

## 3. Diseño

### 3.1 Dónde se acumulan los segmentos con `start`/`end`/`speaker`

Tras el plan 01, `transcribe` ya construye en memoria la lista fusionada de
`TranscriptSegment` (con `speaker`) antes de emitir el `transcript-done` final. Este
plan añade, en ese mismo punto (justo donde hoy se hace `full_lines.join("\n")`,
`whisper.rs:399`), la construcción del documento `TranscriptDoc` completo (ver 5.2) y su
escritura a `<nombre>.json`. No se necesita un canal de acumulación nuevo: se reutiliza
la lista ya fusionada de 01-§3.8.

Si el plan 01 no se aplica (o se aplica después), este plan sigue siendo válido para
WAVs mono: los segmentos con `speaker: null` ya existen hoy en el callback
(`whisper.rs:342-359`), solo hace falta acumular la tupla completa
`(index, start, end, text)` en vez de solo `text` — cambiar `segments_buf` de
`Vec<String>` a `Vec<TranscriptSegment>` (o una lista de tuplas equivalente) es
suficiente y es un cambio aislado en `transcribe`.

### 3.2 Escritura atómica (temp + rename)

Igual que ya hace la descarga de modelos (`whisper.rs:253`,
`fs::rename(&tmp_path, &final_path)`), el sidecar se escribe primero a
`<nombre>.json.tmp` con `serde_json::to_writer_pretty` (o `to_vec_pretty` +
`fs::write`) y luego `fs::rename` al destino final. `rename` en el mismo filesystem es
atómico en macOS (APFS), así que un cierre de la app a mitad de escritura deja como
mucho el `.tmp` huérfano (nunca un `.json` truncado). Se recomienda limpiar `.tmp`
huérfanos de ejecuciones previas al listar (`list_recordings`, ignorar extensión `.tmp`
al escanear, o borrarlos silenciosamente al arrancar) para que no se acumulen basura
tras un crash a mitad de escritura.

**Alternativa descartada — `fs::write` directo:** un crash o kill a mitad de escritura
deja un `.json` truncado que `serde_json::from_str` no puede parsear; forzaría a todo
consumidor a tratar "sidecar presente pero corrupto" como un tercer estado además de
"ausente" / "válido". El temp+rename colapsa ese caso en "ausente", que ya está
definido (3.7). Se descarta el `write` directo.

### 3.3 El `.txt` se sigue escribiendo siempre

Sin cambios respecto a hoy: `fs::write(&text_path, &text)` (`whisper.rs:401`) permanece
intacto, derivando el texto plano de los mismos segmentos ya fusionados
(`text = segments.iter().map(|s| s.text).join("\n")`, en vez de `full_lines.join("\n")`
— mismo resultado, distinta fuente de datos). Es la garantía de que abrir la carpeta de
grabaciones con cualquier editor de texto sigue funcionando sin el sidecar.

### 3.4 Comandos Tauri nuevos

Se añade `read_transcript_doc`, que devuelve el documento estructurado si existe, y se
mantiene `read_transcript` sin cambios (sigue devolviendo el `.txt` plano, para no
romper el fallback legacy actual del frontend — ver 3.7).

```rust
#[tauri::command]
fn read_transcript_doc(path: String) -> Result<Option<TranscriptDoc>, String>
```

`Ok(None)` cuando no hay sidecar (grabación legacy o transcripción mono sin plan 01
aplicado todavía); `Err` solo ante fallo real de I/O o de parseo — un `.json` corrupto
(p. ej. `.tmp` huérfano renombrado a mano, o disco lleno a mitad del `rename`) debe
tratarse como `Ok(None)` con un log de advertencia, **no** como `Err`, porque desde la
UI un sidecar corrupto no debe impedir abrir la grabación — simplemente se pierde la
vista enriquecida y se cae al `.txt` (ver 3.7). Este es el mismo criterio de "degradar,
nunca fallar" que ya rige la ausencia de sidecar en `00-CONTEXT.md:163-164`.

**Alternativa descartada — que `read_transcript` devuelva el doc directamente
(cambiar su tipo de retorno):** rompería el contrato existente que el frontend actual ya
consume como `string` (`App.tsx:503`, `invoke<string>("read_transcript", ...)`); un
comando nuevo es más seguro que cambiar la forma de uno existente y evita coordinar el
cambio de tipo con cualquier otro llamador no evidente en el código auditado.

### 3.5 `list_recordings` / `RecordingEntry`: qué exponer sin leer 200 JSON completos

El objetivo es que listar N grabaciones no cueste parsear N sidecars completos (que
pueden tener cientos de segmentos). Se resuelve leyendo **solo los primeros bytes** del
`.json` de forma estructurada pero parcial, aprovechando que los campos de cabecera
(`version`, `duration_ms`, `model`, `language`, `channels`) preceden a `segments` en el
documento (ver esquema 5.1, que ya los ordena así) — pero un parser JSON no puede parar
a mitad de un array sin leerlo completo de forma trivial con `serde_json` estándar.

**Decisión: leer el fichero completo pero deserializar a un struct "resumen" que no
declara el campo `segments`** (usando `#[serde(deny_unknown_fields)]` **desactivado**,
que es el default de `serde`, así que los campos no declarados —incluido el array
potencialmente largo— simplemente se ignoran durante la deserialización sin
materializarse en memoria como `Vec<TranscriptSegment>`). Esto no ahorra la lectura del
fichero del disco (sigue siendo una lectura de fichero por grabación, igual que ya
ocurre hoy con cada `.wav` para `duration_ms`, `lib.rs:809-820`) pero sí ahorra la
asignación y el parseo profundo del array de segmentos, que es la parte cara si hay
sidecars con miles de líneas. `serde_json::from_reader` sobre un `BufReader` con un
struct que ignora `segments` sigue teniendo que *tokenizar* el JSON completo (no hay
forma de saltar bytes sin un parser de streaming), así que el ahorro real es solo de
alocación, no de I/O ni de CPU de parseo — se documenta esta limitación en vez de
prometer un ahorro que no se puede cumplir con `serde_json` estándar.

```rust
#[derive(Deserialize)]
struct TranscriptSummary {
    version: u32,
    duration_ms: u64,
    model: String,
    language: String,
    channels: ChannelsFlags,
    // `segments`, `marks`, `summary` deliberadamente omitidos
}
```

**Alternativa evaluada y recomendada como mejora futura, no incluida en este plan**:
mantener un índice ligero cacheado (p. ej. `_index.json` en `recording_dir()` con un
resumen por grabación, reescrito incrementalmente al terminar cada transcripción) para
evitar tocar el disco por cada `.json` en cada `list_recordings`. Se deja fuera de
alcance porque introduce un segundo artefacto que puede desincronizarse de la fuente de
verdad (los sidecars individuales) y el caso de uso actual (transcripción personal,
puñado de grabaciones por sesión, no miles) no lo justifica todavía. Si el número de
grabaciones crece a cientos de forma habitual, revisar esta decisión.

**Alternativa descartada — guardar el resumen dentro del propio `.wav` (chunk RIFF
custom):** hound no soporta escribir chunks arbitrarios de forma sencilla y complicaría
la compatibilidad con reproductores externos que no reconocen chunks desconocidos (aunque
el estándar RIFF los permite, es una superficie de riesgo innecesaria). Se descarta.

`RecordingEntry` (`lib.rs:774-782`) gana:

```rust
#[derive(Serialize)]
struct RecordingEntry {
    path: String,
    name: String,
    duration_ms: u64,
    size_bytes: u64,
    modified_secs: i64,
    has_transcript: bool,       // sin cambios: existe el .txt
    has_sidecar: bool,          // nuevo: existe el .json
    model: Option<String>,      // nuevo: de TranscriptSummary si has_sidecar
    language: Option<String>,   // nuevo: idem
}
```

`duration_ms` **no** se lee del sidecar aunque este ya la tenga (evitar dos fuentes de
verdad divergentes): sigue viniendo del header del `.wav` como hoy (`lib.rs:809-820`),
que es más barato y siempre correcto incluso sin transcripción.

### 3.6 `delete_recording` y `reveal_recording`

`delete_recording` (`lib.rs:875-889`) añade el borrado de `<nombre>.json` (y de
`<nombre>.json.tmp` si quedó huérfano) junto al `.txt` existente, con el mismo patrón de
"si existe, borrar; si falla, ignorar silenciosamente" (`lib.rs:885-887`).
`reveal_recording` no necesita cambios: abre Finder sobre el `.wav` (`lib.rs:866-870`),
que ya deja visibles los ficheros hermanos sin que el comando tenga que enumerarlos.

### 3.7 Grabaciones legacy sin sidecar

Comportamiento exacto: `read_transcript_doc` devuelve `Ok(None)`. El frontend, al abrir
una grabación (`openFile`, `App.tsx:497-517`), intenta primero `read_transcript_doc`; si
es `None`, cae al `read_transcript` actual (`.txt` plano) exactamente como hoy
(`App.tsx:503`). Ninguna grabación deja de listarse o abrirse — es la misma garantía que
ya exige `00-CONTEXT.md:126-127`.

### 3.8 Versionado del esquema y migración futura

El campo `version: 1` (ya fijado en el contrato de `00-CONTEXT.md:140`) es la única
palanca de migración. Política: `read_transcript_doc` deserializa a un enum de
versiones futuro si se necesitara (`#[serde(tag = "version")]` no aplica limpio aquí
porque `version` es un entero, no un string — se recomienda un `match doc.version {
1 => ..., v => Err(format!("Unsupported sidecar version {v}")) }` explícito en el
comando). Mientras solo exista la versión 1, no hay lógica de migración que escribir;
este plan solo deja la puerta abierta documentando la convención: cualquier cambio de
esquema que **rompa compatibilidad de lectura** (renombrar o eliminar un campo ya
fijado) debe subir `version` a `2` y `read_transcript_doc` debe saber leer ambas
mientras existan sidecars viejos en disco. Cambios aditivos (campo nuevo opcional) no
requieren subir versión, solo `#[serde(default)]` en el campo nuevo para que sidecars
`version: 1` sin ese campo sigan deserializando.

### 3.9 Re-transcribir: política de merge con `marks` y `summary`

Re-transcribir (mismo fichero, modelo u idioma distinto) sobrescribe `segments`,
`model`, `language`, `duration_ms` — son derivados de la transcripción y deben
reflejar la última pasada. **`marks` (plan 07) y `summary` (plan 06) se preservan**: al
escribir el sidecar nuevo, si ya existía uno en disco, se lee primero (best-effort, sin
fallar si no existe o está corrupto — cae a `marks: []`, `summary: null`) y sus valores
de `marks`/`summary` se copian al documento nuevo antes de escribir. Es un
**read-merge-write**, no un `fs::write` ciego.

Justificación: `marks` son anotaciones manuales del usuario sobre momentos del audio
(independientes del texto transcrito) y `summary` es un resumen generado aparte (plan
06, probablemente costoso de recomputar) — ninguno de los dos deja de ser válido porque
el usuario decida volver a transcribir con otro modelo. **Si el usuario cambia de
idioma de forma que el resumen deja de tener sentido, es responsabilidad del plan 06
invalidar su propio campo, no de este plan silenciarlo** (fuera de alcance aquí; se
señala como punto de coordinación).

**Alternativa descartada — invalidar `marks`/`summary` en cada re-transcripción:**
simple de implementar pero destructivo sin necesidad: los `marks` en particular son
anotaciones de tiempo (`at_ms`) que no dependen en absoluto del texto transcrito. Se
descarta.

**Alternativa descartada — versionar por transcripción (histórico de sidecars,
`<nombre>.v2.json`):** resuelve el merge de forma distinta (no hay que fusionar, cada
transcripción es un documento nuevo) pero multiplica ficheros en disco y complica
`list_recordings`/`delete_recording` (¿cuál es "el" sidecar de una grabación?). Se
descarta por la misma razón que el plan 01 descartó los WAV separados: multiplica el
manejo de ficheros sin necesidad real.

## 4. Cambios por fichero

- **`src-tauri/src/whisper.rs`**
  - Nuevos structs `TranscriptDoc`, `SidecarChannels`, y el `TranscriptSummary` interno
    de listado (aunque este último puede vivir en `lib.rs` junto a `RecordingEntry` si
    se prefiere no exponerlo fuera del módulo de whisper — decisión de organización
    menor, sin impacto de diseño).
  - `transcribe` (`whisper.rs:284-418`): al terminar, construye `TranscriptDoc`,
    aplica el read-merge-write de 3.9, escribe con temp+rename (3.2), y sigue
    escribiendo el `.txt` (3.3) a partir de los segmentos ya fusionados.
- **`src-tauri/src/lib.rs`**
  - `RecordingEntry` (`lib.rs:774-782`): campos nuevos (3.5).
  - `list_recordings` (`lib.rs:785-833`): lee `<nombre>.json` con `TranscriptSummary`
    si existe.
  - Nuevo comando `read_transcript_doc` (3.4).
  - `delete_recording` (`lib.rs:875-889`): borra `.json` y `.json.tmp` huérfano.
  - `run()` / `invoke_handler` (`lib.rs:963-985`): registrar `read_transcript_doc`.
- **`src/App.tsx`**: tipo `TranscriptDoc` espejo del esquema; `openFile` (`App.tsx:497`)
  intenta `read_transcript_doc` antes de `read_transcript`; `RecordingEntry` (frontend,
  `App.tsx:52-59`) gana `has_sidecar`/`model`/`language` para pintarlos en la lista de
  ficheros (`App.tsx:827-845`) sin abrir cada transcripción.

## 5. Contratos

### 5.1 Esquema `TranscriptDoc` (extiende el contrato de `00-CONTEXT.md:138-159`)

```jsonc
{
  "version": 1,
  "audio": "rek-20260811-103000.wav",
  "created_at": "2026-08-11T10:30:00Z",
  "duration_ms": 1834000,
  "model": "small",
  "language": "es",
  "channels": { "mic": true, "system": true },
  "segments": [
    { "index": 0, "start": 12.34, "end": 15.02, "speaker": "me", "text": "…" }
  ],
  "marks": [],
  "summary": null
}
```

Sin renombrar ni quitar campos respecto al contrato base; no se añaden campos nuevos de
cabecera en este plan más allá de los ya fijados (los planes 06/07 son dueños de
`summary`/`marks` respectivamente).

### 5.2 Comando `read_transcript_doc`

```rust
#[tauri::command]
fn read_transcript_doc(path: String) -> Result<Option<TranscriptDoc>, String>
```

- `path`: ruta al `.wav` (igual convención que `read_transcript`, deriva el sidecar con
  `with_extension("json")`).
- `Ok(None)`: sin sidecar, o sidecar corrupto/ilegible (se loggea con `eprintln!`, no se
  propaga como error).
- `Err`: reservado para fallos de la propia llamada (p. ej. `path` vacío) — en la
  práctica, con la política anterior, este comando casi nunca debería devolver `Err`.

### 5.3 `RecordingEntry` (ver 3.5 para el struct completo)

Campos nuevos: `has_sidecar: bool`, `model: Option<String>`, `language: Option<String>`.

## 6. Migración / compatibilidad

- Grabaciones sin `.json`: `has_sidecar: false`, `model`/`language`: `None`,
  `read_transcript_doc` → `Ok(None)`. El frontend sigue usando `read_transcript` como
  única fuente, sin cambios de comportamiento visibles.
- Grabaciones transcritas antes de este plan pero después del plan 01 (si se aplicara
  fuera de orden): no aplica — sin este plan no hay escritura de sidecar, así que no
  hay estado intermedio real que migrar.
- Sidecar `version: 1` es la única versión; no hay lógica de migración de versiones
  todavía, solo la convención documentada en 3.8.

## 7. Plan de verificación

1. Transcribir una grabación nueva y confirmar que aparecen `<nombre>.json` **y**
   `<nombre>.txt` junto al `.wav`, y que no queda ningún `<nombre>.json.tmp` residual.
2. Abrir el `.json` con un editor y validar contra el esquema 5.1 (campos, tipos,
   `segments` no vacío si hubo texto).
3. Matar el proceso (`kill -9`) del backend durante una transcripción larga (modelo
   grande) y confirmar que no queda un `.json` truncado — a lo sumo un `.json.tmp`.
4. Llamar `read_transcript_doc` sobre una ruta sin sidecar y confirmar `Ok(None)`.
5. Corromper a mano un `.json` (truncar con `echo` a mitad) y confirmar que
   `read_transcript_doc` devuelve `Ok(None)` y no `Err`, y que abrir esa grabación en la
   UI cae al `.txt` sin mensaje de error visible al usuario.
6. `list_recordings` con 20+ grabaciones mezclando legacy (sin sidecar) y nuevas (con
   sidecar) y confirmar que `has_sidecar`/`model`/`language` son correctos por fila sin
   errores ni ralentización perceptible.
7. Re-transcribir una grabación que ya tenía `marks` (simulados a mano en el `.json`
   antes de re-transcribir) y confirmar que sobreviven tras la segunda transcripción.
8. `delete_recording` sobre una grabación con `.wav` + `.txt` + `.json` y confirmar que
   los tres desaparecen.

## 8. Riesgos y estimación

- **Riesgo medio**: el ahorro de `TranscriptSummary` en `list_recordings` es solo de
  alocación, no de I/O/CPU de parseo (documentado en 3.5) — si el número de grabaciones
  crece mucho, este plan no basta y hay que revisitar el índice cacheado descartado.
- **Riesgo bajo**: el read-merge-write de 3.9 introduce una lectura extra por
  transcripción (leer el sidecar viejo antes de sobrescribirlo); coste despreciable
  frente al tiempo de inferencia de whisper.
- **Riesgo bajo**: `rename` atómico asume que `.tmp` y destino están en el mismo
  filesystem — cierto por construcción (`recording_dir()` es un único directorio), no
  requiere manejo especial.
- **Estimación**: **S** (sidecar + comando + listado ampliado + merge), asumiendo que
  el plan 01 ya deja disponible la lista de segmentos con `speaker`; si este plan se
  implementa antes del 01, el trabajo de acumular segmentos con timestamp en
  `transcribe` se hace aquí igualmente y la estimación no cambia sustancialmente.
