# 17 · Búsqueda en la biblioteca

> **Estado: implementado.** Nuevo `src-tauri/src/search.rs` (`normalize`,
> `terms_of`, `matches`, `snippet_around`, `search_one`, `search_in`, comando
> `search_recordings`, `Snippet`/`SearchHit`). En `lib.rs`,
> `recording_audio_paths` extraído de `scan_recordings` y `dedupe_converted`
> reescrito para operar sobre rutas, de modo que listado y búsqueda comparten un
> único recorrido. En `App.tsx`/`App.css`: input de búsqueda con debounce de
> 200 ms, filas de acierto con fragmentos, `⌘F`, y salto al segmento vía
> `data-at-ms` + `scrollIntoView`. 11 tests Rust nuevos (220 en verde,
> `cargo test --lib`), `npm test` y `npm run build` en verde. Pendiente
> verificación manual: §7.1-§7.3 y §7.8-§7.9 con la UI real, y **§7.4 sin hacer**
> (ver abajo).
>
> Desviaciones respecto a lo planificado:
>
> - **§7.4 no se ha medido.** El número de latencia con 300 grabaciones sintéticas
>   —el que decide si el índice de §3.3(b) llega a existir— sigue pendiente. Hasta
>   entonces la decisión de no indexar se sostiene en el argumento de corrección,
>   no en datos.
> - `dedupe_converted` pasa a trabajar sobre `Vec<PathBuf>` en vez de sobre
>   `Vec<RecordingEntry>`, y se aplica **antes** de construir las filas. Sale
>   gratis y de paso ahorra un parseo de sidecar por fila descartada. Su test se
>   reescribió y gana un caso: una grabación en carpeta que comparte stem con una
>   plana no debe colapsarse.
> - El módulo lee el sidecar como `serde_json::Value` en vez de
>   `whisper::TranscriptDoc`, siguiendo el precedente documentado de `webhook.rs`
>   y `summarize.rs`: así `search.rs` no queda tras `#[cfg(target_os = "macos")]`.
> - Añadido, no planificado: la consulta se limpia al salir del drawer de ficheros.
>   Volver a una lista filtrada que no recuerdas haber escrito se lee como que han
>   desaparecido grabaciones.

## 1. Objetivo

Encontrar una grabación por lo que se dijo dentro, no solo por su fecha.

## 2. Estado actual

El drawer de ficheros lista y ordena, pero no busca. `list_recordings` (`lib.rs:2681`)
delega en `scan_recordings` (`lib.rs:2686`), que recorre el directorio, acepta audio plano
y carpetas de grabación (`paths::folder_audio`), deduplica WAV/FLAC
(`dedupe_converted`, `lib.rs:2731`) y ordena por `modified_secs` descendente. Cada fila es
un `RecordingEntry` (`lib.rs:2586`) con nombre, duración, tamaño, modelo, idioma y flags de
sidecar.

Dos datos que condicionan el diseño:

- **Ya se lee el sidecar de cada grabación en cada listado.** `recording_entry_from_meta`
  llama a `whisper::transcript_summary` (`lib.rs:2632` → `whisper.rs:1220`) por fichero. El
  coste por grabación no es nuevo; lo que no existe es leer el *texto*.
- **`00-CONTEXT.md`, punto 3 de coordinación abierta**, ya avisó de que este listado no
  escala y de que con `serde_json` estándar no se puede saltar el array `segments` sin
  parsearlo. Sigue sin resolver, y este plan no lo resuelve: lo mide.

El texto está en dos sitios: `.txt` hermano (`read_transcript`, `lib.rs:2754`) y
`segments[]` del sidecar `.json`. En el frontend, `files-head` tiene cuatro columnas
(`App.tsx:2237-2242`) y la lista no filtra nada (`App.tsx:2261`).

## 3. Diseño

### 3.1 Qué se busca

Todo lo que es texto humano de esa grabación: **nombre del fichero** (y `original_name`
para los imports, `lib.rs:2604`), **texto del transcript**, **etiquetas de las marcas**
(plan 07) y **el resumen** si existe (plan 06).

Fuera: modelo e idioma. Son filtros de otra naturaleza —conjuntos cerrados, no texto
libre— y meterlos en la misma caja hace que buscar "es" devuelva media biblioteca.

### 3.2 En Rust, no en el frontend

Lo rápido de escribir sería mandar todos los transcripts al webview y filtrar en JS. Es
también lo peor: 200 grabaciones × ~100 KB son ~20 MB cruzando el puente IPC, y con
debounce o sin él ese coste se paga entero al abrir el drawer. Comando nuevo
`search_recordings(query)` que hace el trabajo en Rust y devuelve **solo aciertos con su
contexto**.

### 3.3 Sin índice en v1, con el número medido

**(a) Búsqueda en caliente:** por consulta, recorrer el directorio y leer el texto de cada
grabación.

**(b) Índice persistente** en el app data dir: por grabación, `mtime` + texto normalizado,
invalidado al cambiar.

Se elige **(a)**, y (b) queda documentado como el paso siguiente cuando duela de verdad. La
razón no es pereza: (b) necesita invalidación correcta ante borrados
(`delete_recording`, `lib.rs:2939`), re-transcripciones, `delete_transcript`
(`whisper.rs:1160`), imports, conversiones a FLAC y ediciones a mano del `.txt` —el
usuario tiene acceso a la carpeta— y un índice desincronizado no da resultados peores,
da **resultados falsos**, que en una función de búsqueda es la manera más rápida de perder
la confianza del usuario.

Dos mitigaciones baratas de (a), ambas en el plan:

- **Debounce de 200 ms** en el frontend. Sin él se lanza una pasada por tecla pulsada.
- **Tope por grabación:** se recogen como máximo **3 fragmentos** por fichero y se deja de
  buscar en él. La cuenta total de aciertos no se muestra, así que no hay razón para
  seguir leyendo.

§7.4 mide el tiempo real con una biblioteca sintética de 300 grabaciones y **el número se
escribe en este documento**. Ese número es el que decidirá si (b) llega a existir.

### 3.4 Emparejado: sin acentos, y todos los términos

Dos funciones puras, testeables —lo que en este repo es la norma, no un extra:

```rust
fn normalize(s: &str) -> String;                  // minúsculas + plegado de acentos
fn matches(haystack: &str, terms: &[String]) -> bool;
```

- **Plegado de acentos obligatorio.** Buscar "grabacion" tiene que encontrar "grabación":
  en español no es una comodidad, es el caso normal. Se plegan las vocales acentuadas y la
  `ü`. **La `ñ` no se pliega:** hacerlo haría que "año" encontrara "ano", y el ridículo es
  un coste peor que la comodidad que aporta.
- Sin dependencias nuevas: una tabla de reemplazo explícita, no `unicode-normalization`.
- **Multi-término en AND**, en cualquier orden: `factura marzo` encuentra la grabación que
  menciona las dos cosas, no las que mencionan cualquiera. Búsqueda de frase exacta con
  comillas: fuera de v1, y decirlo aquí para que no se cuele como "obvio".

### 3.5 De dónde sale cada fragmento

Cuando existen sidecar y `.txt`, **gana el sidecar**, porque sus `segments[]` llevan
`start`/`end` y permiten saltar al momento exacto. El `.txt` es el fallback para
grabaciones legacy (la regla de degradación de `00-CONTEXT.md`).

```rust
struct Snippet { at_ms: Option<u64>, text: String }
struct SearchHit {
    path: String, name: String, modified_secs: i64, duration_ms: u64,
    snippets: Vec<Snippet>,
    /// Dónde acertó: "name" | "text" | "marks" | "summary".
    matched_in: Vec<String>,
}
```

El fragmento se recorta alrededor del acierto —unas 60 letras a cada lado, cortando por
espacio para no partir palabras— porque la fila del drawer tiene 472 px y un segmento
entero no cabe.

### 3.6 UI dentro de 472 px

- El input **sustituye** a `files-head` (`App.tsx:2237`) mientras hay consulta. Las dos
  cosas a la vez no caben, y la cabecera de columnas no aporta nada mientras se busca.
- Cada acierto es la fila normal más una segunda línea con el fragmento y el término
  resaltado. `date`, `name` y `dur` se mantienen: se sigue viendo *qué* grabación es.
- **Consulta vacía = listado de siempre.** El comportamiento por defecto del drawer no
  cambia.
- `Cmd+F` con el drawer de ficheros abierto enfoca el input. Es un atajo **de ventana**,
  no global: el plugin `global-shortcut` (plan 07) no interviene, porque secuestrar el
  `Cmd+F` del sistema entero para esto sería desproporcionado.
- La fila `LIVE` (`App.tsx:2244`) desaparece mientras hay consulta: no tiene transcript
  sobre el que buscar.

### 3.7 Saltar al momento

Pulsar un fragmento con `at_ms` abre el transcript de esa grabación y hace scroll hasta ese
segmento. El transcript ya renderiza segmentos indexados (`App.tsx:3017`) y ya hay un
`transcriptBodyRef` (`App.tsx:3009`), así que es un `scrollIntoView` sobre el índice —cero
backend nuevo. Los fragmentos con `at_ms: None` (legacy, nombre, resumen) solo abren la
grabación.

## 4. Cambios por fichero

- **`src-tauri/src/search.rs`** (nuevo): `normalize`, `matches`, recorte de fragmentos,
  recolección por grabación y el comando. Módulo propio: son funciones puras con muchos
  tests, y `lib.rs` ya tiene 3 700 líneas.
- **`src-tauri/src/lib.rs`**: `mod search;`, el comando en el `invoke_handler`
  (`lib.rs:3553`), y exponer el recorrido de `scan_recordings` (`lib.rs:2686`) para no
  duplicar la lógica de carpetas y de deduplicación WAV/FLAC.
- **`src-tauri/src/whisper.rs`**: un lector que devuelva `segments[]` sin construir el
  `TranscriptDoc` completo si resulta barato; si no, reusar `transcript_doc`
  (`whisper.rs:1195`) tal cual y anotarlo en §7.4 como parte del coste medido.
- **`src/App.tsx`**: estado de consulta con debounce, render de aciertos, `Cmd+F`, y el
  salto al segmento.

## 5. Contratos

```rust
#[tauri::command]
fn search_recordings(query: String) -> Result<Vec<SearchHit>, String>;
```

- Consulta vacía o solo espacios ⇒ `Ok(vec![])`. El frontend ya sabe que eso significa
  "muestra el listado normal"; devolver todo sería mandar la biblioteca entera por IPC para
  nada.
- Orden del resultado: por `modified_secs` descendente, **el mismo que el listado**. Un
  orden por relevancia obligaría a inventar un ranking sin datos para sostenerlo; la
  recencia es un criterio que el usuario ya entiende de este drawer.

```ts
type Snippet  = { at_ms: number | null; text: string };
type SearchHit = {
  path: string; name: string; modified_secs: number; duration_ms: number;
  snippets: Snippet[]; matched_in: string[];
};
```

## 6. Migración y compatibilidad

- No se escribe nada en disco: no hay índice, no hay sidecar nuevo, no hay formato que
  migrar. La función se puede quitar sin dejar rastro.
- Grabaciones legacy (sin sidecar, `.txt` plano) son buscables por nombre y por texto; solo
  pierden el salto al momento, que es exactamente la degradación que manda
  `00-CONTEXT.md`.
- Grabaciones sin transcribir aparecen solo si el acierto está en el nombre o en una
  etiqueta de marca. Correcto: no hay texto donde buscar.
- WAV y FLAC de la misma grabación no pueden salir dos veces: se reusa
  `dedupe_converted` (`lib.rs:2731`) en lugar de repetir su criterio.

## 7. Plan de verificación

1. **Acierto en texto.** Grabar diciendo una frase concreta, transcribir, buscar tres
   palabras de ella: aparece la grabación con el fragmento correcto.
2. **Acentos.** Buscar sin tildes lo que se dijo con tildes, y al revés. Y comprobar que
   `año` **no** encuentra `ano` (§3.4).
3. **AND.** Con dos grabaciones que mencionan una palabra cada una y una que menciona las
   dos, buscar las dos palabras: solo sale la tercera.
4. **Coste, y anotar el número aquí.** Generar 300 grabaciones sintéticas con transcripts
   de ~100 KB y medir el tiempo de una consulta. Con eso se decide (b) de §3.3.
5. **Legacy.** Un `.wav` con `.txt` y sin `.json`: se encuentra, el fragmento no ofrece
   salto al momento y no hay error en consola.
6. **Carpetas.** Con el layout `Folder` (plan 12), los aciertos salen igual y con la ruta
   correcta.
7. **FLAC + WAV.** Dejar los dos ficheros de una misma grabación y comprobar que sale una
   sola fila.
8. **Salto al momento.** Pulsar un fragmento y comprobar que el transcript abre y hace
   scroll al segmento correcto, no al principio.
9. **UI.** Vaciar la consulta y comprobar que vuelve el listado con su cabecera. Grabar y
   comprobar que la fila `LIVE` reaparece al vaciar. `Cmd+F` con el drawer cerrado no
   debe hacer nada.
10. **Tests unitarios** de `normalize`, `matches` (uno, varios, ninguno, mayúsculas mezcladas)
    y del recorte de fragmentos (acierto al principio, al final, palabra más larga que la
    ventana, acierto en un texto de una sola palabra).

## 8. Riesgos

- **Latencia con bibliotecas grandes.** El riesgo asumido a cambio de no mantener un
  índice. §7.4 lo cuantifica en vez de dejarlo en una intuición.
- **Plegado de acentos hecho a mano.** Cubre español e inglés y se queda corto para otros
  idiomas; aceptable mientras la app tenga selector `ES / EN / Auto`, y es una tabla, no
  una arquitectura, así que ampliarla es trivial.
- **Fragmentos que revelan contenido en pantalla compartida.** El drawer se abre sobre lo
  que el usuario esté proyectando; es el mismo riesgo que ya tiene el transcript abierto y
  la razón por la que el plan 07 dejó las marcas accesibles sin abrir el drawer. No se
  añade mitigación nueva, se anota.
- **Expectativa de búsqueda difusa.** Quien escriba "reunion con juan" esperando
  coincidencia parcial por palabra suelta no la tendrá (AND estricto). Es el
  comportamiento correcto por defecto, pero conviene tenerlo escrito antes de que llegue
  como un bug.

**Estimación: M.** El backend es un módulo de funciones puras con tests; el trabajo real
está en la UI —input, fragmentos resaltados y salto al segmento— dentro de 472 px.
