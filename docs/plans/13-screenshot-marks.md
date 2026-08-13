# Plan 13 — Capturas de pantalla ancladas al transcript

> **Estado: implementado.** Nuevo `src-tauri/src/screenshot.rs` (`CaptureMode`,
> trait `ShotLauncher` + `ScreenCaptureCli`, `capture`), `shot(n)`/`shots()`/
> `next_shot_index()` en `paths.rs`, comando `capture_screenshot` (async +
> `spawn_blocking`) con dos items de tray y el atajo `screenshot` en `config.rs`
> (`Cmd+Alt+S`), campo `image` en `Mark`, `image`/`image_path` en
> `AnchoredMark`, borrado de capturas en `delete_recording_in`, `![](…)` en
> `export.rs::mark_line`, y botón `◱` + miniatura en `App.tsx`/`App.css`. Los 6
> puntos automatizables de §7 tienen test; 9 tests nuevos, 198 en verde
> (`cargo test --lib`). Pendiente verificación manual: §7.7 y §7.8, más el
> `asset://` de la miniatura, que necesitan el binario compilado.
>
> Desviaciones respecto a lo planificado:
> - **El `at_ms` lleva el mismo retroceso de 5 s que `mark_moment`**
>   (`retro_offset`). El plan solo fija "el mismo reloj que ya usan las marcas";
>   se aplica también su pullback porque el motivo es idéntico — la captura
>   reacciona a lo que se acaba de decir, no a lo que se dice mientras se
>   arrastra la selección.
> - **Dos items de tray, no uno**: "Capture Screen…" (selección) y "Capture Full
>   Screen". El atajo global sigue siendo uno solo, el de selección: pantalla
>   completa existe justo para cuando la cruceta la verían los demás, y ahí el
>   tray está a mano. En la ventana, `⌥`+clic en `◱` hace la completa.
> - **`whisper.rs` no se toca.** `TranscriptDoc.marks` es `Vec<Value>` opaco, así
>   que el campo `image` viaja intacto por el read-merge-write y
>   `delete_transcript` ya lo conservaba: escribir código ahí habría sido
>   duplicar la garantía que da el tipo. Sí se le añadió test (§7.5).
> - **`AnchoredMark` devuelve además `image_path` absoluto**, resuelto en Rust
>   con `RecordingPaths::container()`: el frontend necesita una ruta para
>   `convertFileSrc`, y derivarla en TypeScript habría sacado de `paths.rs` la
>   única regla que el plan 12 centralizó. Un `image` con `../` en un sidecar
>   editado a mano se descarta al leerlo.
> - **La miniatura obliga a `protocol-asset`**: feature de la crate `tauri` más
>   `assetProtocol` con scope `$AUDIO/Rek/**` y `$DOCUMENT/Rek/**` en
>   `tauri.conf.json`. No hay permiso ACL que añadir a `capabilities`. La
>   alternativa (devolver la imagen en base64 por IPC) metía megabytes en el
>   webview por cada captura.

## 1. Objetivo

Durante una reunión, capturar lo que hay en pantalla desde el tray o con un atajo, y que
esa imagen quede anclada al instante exacto del transcript. Al exportar a Markdown, las
capturas aparecen dentro del documento, en su sitio.

Recoge lo que el transcript no puede: la slide, el diagrama, el dashboard que alguien
comparte y comenta con un "como veis aquí".

## 2. Estado actual

Casi todo lo necesario existe ya, y ese es el argumento principal a favor de esta feature:

| Pieza | Dónde |
|---|---|
| Marcas con `at_ms` en el sidecar | Plan 07 |
| Item de tray y atajo global para marcar | Plan 07 |
| Anclaje marca → segmento del transcript | Plan 07, recalculado al leer |
| Sección `## Marcas` en el export Markdown | Plan 03 |
| Derivación centralizada de rutas | Plan 12, `RecordingPaths` |
| Permiso de Grabación de Pantalla | Ya obligatorio para el audio de sistema |

**Una captura es una marca con una imagen pegada.** No hay que inventar el instante, ni el
anclaje, ni la sección del documento.

Verificado: `/usr/sbin/screencapture` está disponible, con `-i` (selección interactiva),
`-w` (ventana), `-x` (sin sonido). La app **no está en sandbox** (`Entitlements.plist` no
declara `app-sandbox`), así que puede invocarlo.

## 3. Diseño

### 3.1 El instante es cuando se invoca, no cuando se suelta el ratón

**La trampa principal.** `screencapture -i` bloquea mientras el usuario arrastra la
selección, y eso puede tardar varios segundos. Si el `at_ms` se toma al terminar, la
captura queda anclada al segmento equivocado — justo después de que se dijera lo que
motivó capturarla.

Hay que **capturar `effective_elapsed_ms` antes de lanzar el subproceso** y usar ese valor.
El mismo reloj que ya usan las marcas: cuenta con las pausas.

### 3.2 Modos de captura

- **Selección interactiva** (`screencapture -i -x`): la cruceta nativa que el usuario ya
  conoce. Por defecto.
- **Pantalla completa** (`screencapture -x`): sin interacción. **Importante cuando estás
  compartiendo pantalla**, porque la cruceta de selección la ven los demás. Este modo no
  se ve.

`-x` en ambos: el obturador sonando en mitad de una reunión, grabándose además por el
canal de sistema, no.

### 3.3 Cancelar no debe dejar rastro

Si el usuario pulsa Esc, `screencapture` termina sin escribir fichero. Hay que
comprobarlo por la existencia del fichero y **no crear la marca**. Una marca sin imagen
apuntando a nada es peor que no haber hecho nada.

### 3.4 Dónde se guardan

Por `RecordingPaths` (plan 12), nunca derivando rutas a mano:

```
paths.shot(n)  ->  <container>/<stem>.shot-01.png
```

En formato de carpeta caen dentro de la carpeta de la grabación, ordenadas junto al resto.
En formato plano caen al lado, como el resto de hermanos. Una sola regla, los dos formatos,
sin nivel de directorio nuevo — la misma propiedad que hace mantenible el plan 12.

PNG, no JPEG: el contenido es texto y diagramas, donde los artefactos de compresión se
ven. Una selección típica pesa poco; una pantalla 5K completa puede irse a ~10 MB, lo cual
es aceptable para algo que el usuario pide una docena de veces por reunión, y no algo que
ocurra solo.

### 3.5 Esquema

`marks[]` gana un campo opcional. Aditivo: los sidecars existentes siguen leyéndose y un
build viejo ignora el campo.

```jsonc
{ "at_ms": 421000, "label": null, "image": "2026-08-13_09-45-12.shot-01.png" }
```

**Nombre de fichero relativo, no ruta absoluta.** Mover o renombrar la carpeta de
grabaciones no debe romper las referencias, y el Markdown exportado se resuelve solo si la
imagen está al lado.

### 3.6 Solo mientras se graba

El item del tray se habilita con los mismos criterios que el de marcar, que ya distingue
grabando de parado. Sin grabación no hay línea temporal a la que anclar.

### 3.7 Export a Markdown

La sección `## Marcas` del plan 03 ya renderiza las marcas con su timestamp. Las que
tengan imagen añaden `![](<nombre>)` debajo.

Ruta relativa para que Obsidian y GitHub la resuelvan. **Alternativa descartada — base64
embebido**: da un `.md` único y portable, pero multiplica su tamaño por cada captura y lo
vuelve ilegible en un editor de texto. Puede añadirse después como opción de export si
hace falta mandarlo por correo.

### 3.8 UI

- **Tray**: item "Capture screen" junto a "Mark", y un atajo global nuevo en la sección
  `hotkeys` de la config (tipada, plan 07).
- **Drawer de transcripción**: las marcas ya se pintan junto a su segmento. Las que tengan
  imagen muestran una miniatura pequeña; al pulsarla, revelar en el Finder con el comando
  que ya existe. En 472 px de ancho, miniatura modesta y con `title`.

### 3.9 Las capturas son del usuario

Igual que las marcas: `delete_recording` se las lleva, **`delete_transcript` no**. No
derivan de la transcripción — son algo que el usuario decidió guardar.

## 4. Cambios por fichero

- **`src-tauri/src/screenshot.rs`** *(nuevo)*: invocación de `screencapture` fuera del hilo
  principal, detección de cancelación, numeración del fichero.
- **`src-tauri/src/paths.rs`**: `shot(n)` y enumeración de las capturas existentes, para
  que el borrado y el export las encuentren.
- **`src-tauri/src/lib.rs`**: comando de captura, item de tray, atajo, borrado.
- **`src-tauri/src/whisper.rs`**: campo `image` en la marca; `delete_transcript` lo conserva.
- **`src-tauri/src/export.rs`**: imagen en la sección de marcas.
- **`src-tauri/src/config.rs`**: atajo nuevo en `hotkeys`.
- **`src/App.tsx`**: miniatura junto a la marca.

## 5. Contratos

```rust
#[tauri::command]
async fn capture_screenshot(mode: CaptureMode) -> Result<Option<Mark>, String>;
// Ok(None) = el usuario canceló la selección. No es un error.
```

## 6. Migración

Ninguna: campo aditivo, grabaciones existentes intactas.

## 7. Plan de verificación

Tests:
1. El `at_ms` sale del instante de invocación, no del de finalización (inyectar un reloj
   y un lanzador falso que tarde).
2. Cancelar —lanzador que no escribe fichero— no crea marca ni deja basura.
3. La numeración no colisiona con capturas ya existentes de la misma grabación.
4. El Markdown incluye `![](…)` para las marcas con imagen y no para las demás.
5. `delete_transcript` conserva las capturas; `delete_recording` se las lleva.
6. Un sidecar sin el campo `image` sigue leyéndose (compatibilidad).

Manual:
7. Capturar en modo selección durante una grabación y comprobar que la miniatura cae junto
   al segmento correcto.
8. Capturar en modo pantalla completa mientras se comparte pantalla y confirmar que no
   aparece ninguna cruceta ni suena el obturador.

## 8. Riesgos y estimación

**Estimación: M**, y la mayor parte es fontanería de UI y export.

- **Medio — el instante equivocado** (§3.1). Silencioso: la captura aparece anclada unos
  segundos tarde y nadie sabe por qué.
- **Medio — el subproceso bloquea.** Fuera del hilo principal, o congela la ventana como
  ya hicieron `download_model` y tres comandos más.
- **Bajo — tamaño en disco.** Visible y bajo control del usuario.
- **A tener presente**: esto escribe imágenes de la pantalla al disco. Es siempre manual y
  nunca automático, y conviene que siga siendo así.
