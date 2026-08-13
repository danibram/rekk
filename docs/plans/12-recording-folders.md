# Plan 12 — Carpeta por grabación, con el formato plano soportado

> **Estado: implementado.** Nuevo `src-tauri/src/paths.rs` con `Layout`,
> `RecordingPaths` (`for_audio` puramente léxica, `create_new`, `sidecar`,
> `container`, `key`, `discard_if_unused`), `recording_stem`/`import_stem` y
> `folder_audio`. Las ~33 derivaciones de `lib.rs`, `whisper.rs`, `encode.rs`,
> `summarize.rs`, `export.rs` y `webhook.rs` pasan por él: `grep -rn
> with_extension src-tauri/src/` solo devuelve las dos de `config.rs`. En
> `lib.rs`: `scan_recordings` con los dos escaneos, `delete_recording_in` con
> `remove_dir` no recursivo, `reveal_recording` abriendo la carpeta,
> `sweep_orphaned_encodes` bajando un nivel. Sección tipada `storage` en
> `config.rs` (`layout: folder|flat`, por defecto `folder`) con
> `get_storage_layout`/`set_storage_layout` y selector en PATHS del setup. Los
> 6 puntos automatizables de §7 tienen test (el 7 sin la inferencia real); 12
> tests nuevos, 189 totales en verde. Pendiente verificación manual: §7.8 y
> §7.9 (requieren el Finder y una grabación real).
>
> Desviaciones respecto a lo planificado:
> - **`dedupe_converted` pasa a indexar por carpeta+stem**, no por el stem
>   suelto: con el formato de carpeta un `x.flac` plano habría hecho desaparecer
>   de la lista una grabación de carpeta llamada también `x` — justo el caso que
>   §7.2 obliga a distinguir.
> - **`create_new` desambigua con `-N` en los dos formatos.** El plano no lo
>   hacía (dos grabaciones en el mismo segundo se pisaban en silencio); el
>   import sí. Se unifica en la regla que ya aplicaba `import_dest_path`.
> - **Los importados conservan el prefijo `rekk-import-` también en carpeta**
>   (`rekk-import-2026-08-13_09-45-12`): el plan no fija su nombre, y mantener
>   la distinción de plan 08 §4 solo cuesta que los imports ordenen como su
>   propio grupo cronológico en vez de intercalados.
> - **`reveal_recording` solo redirige a la carpeta cuando la ruta es el audio
>   de la grabación.** Ese mismo comando revela el `.md`/`.srt`/`.vtt` recién
>   exportado desde el toast, y ahí el usuario pidió ese fichero concreto.
> - **`RecordingPaths::discard_if_unused`**: `create_new` crea la carpeta antes
>   de que exista el WAV, así que un fallo al crearlo o un import que no
>   arranca la devuelven en vez de dejar una carpeta vacía en el Finder.
> - **Sin `validate_storage`**: `Layout` es un enum cerrado, así que no queda
>   nada que validar que serde no haya rechazado antes.
> - **El test de §7.7 siembra el sidecar en vez de transcribir**: la inferencia
>   necesita un modelo de varios GB. Cubre toda la derivación de rutas de la
>   cadena, no la inferencia del medio.

## 1. Objetivo

Que cada grabación nueva viva en su propia carpeta con fecha y hora legibles y
ordenables por nombre, **sin dejar de soportar** el formato actual, donde todo cuelga
plano del mismo directorio.

## 2. Estado actual

Todo va plano en `recording_dir()` = `~/Music/Rek/`:

```
rek-20260812-181915.wav | .flac | .txt | .json | .md | .srt | .vtt | .flac.part | .json.tmp
```

Los hermanos se derivan con `path.with_extension(...)` **desperdigado por el código**:
**35 llamadas en 7 ficheros** (`lib.rs` 11, `whisper.rs` 8, `encode.rs` 6, `summarize.rs` 4,
`export.rs` 2, `webhook.rs` 2, `config.rs` 2). Las dos de `config.rs` son de
`config.json.part`/`.bak` y **no tienen nada que ver con grabaciones**: no se tocan.

El nombre `rek-20260812-181915` ordena bien pero cuesta leerlo, y no separa fecha de hora.

## 3. Diseño

### 3.1 Centralizar la derivación primero

**Esta es la decisión de la que depende todo lo demás.** Con ~31 sitios derivando rutas a
mano, añadir un segundo formato garantiza que alguno se quede con el viejo y produzca un
fichero huérfano que nadie encuentra.

Se introduce un tipo único —`RecordingPaths`— dueño de toda la derivación, y **las ~31
llamadas pasan por él**. Ningún módulo vuelve a hacer `with_extension` sobre una grabación.

```rust
pub struct RecordingPaths { /* raíz + stem + layout detectado */ }

impl RecordingPaths {
    pub fn for_audio(audio: &Path) -> Self;   // detecta el layout del que ya existe
    pub fn create_new(dir: &Path, stem: &str, layout: Layout) -> Result<Self, String>;
    pub fn audio_wav(&self) -> PathBuf;
    pub fn audio_flac(&self) -> PathBuf;
    pub fn sidecar(&self, ext: &str) -> PathBuf;  // txt, json, md, srt, vtt, json.tmp…
    pub fn container(&self) -> PathBuf;           // la carpeta, o el dir raíz si es plano
}
```

### 3.2 Nombre de la carpeta

`2026-08-13_09-45-12`

- Ordena cronológicamente por nombre, que es el requisito.
- Fecha y hora separadas por `_` y sus componentes por `-`: se leen de un vistazo.
- **Sin `:`** — en macOS el Finder intercambia `:` y `/` y produce nombres rotos.
- **Sin espacios**, que complican cualquier uso desde terminal.

### 3.3 Dentro de la carpeta se repite el stem

`2026-08-13_09-45-12/2026-08-13_09-45-12.flac`

Redundante a la vista, y es a propósito. Con esta convención **los dos formatos se
diferencian en exactamente un `join` de ruta**, y toda la lógica de hermanos —incluidos
los `.tmp` y `.part`— sigue funcionando igual. Es lo que evita que este plan se convierta
en 31 reescrituras a medida, cada una con su bug.

Además protege al arrastrar: un `transcript.md` sacado a Obsidian no dice de qué reunión
es; un `2026-08-13_09-45-12.md`, sí.

**Alternativa descartada — nombres cortos dentro (`audio.flac`, `transcript.txt`)**: más
bonito en el Finder, pero obliga a que cada sitio sepa en qué formato está para saber cómo
se llama el fichero, que es justo lo que 3.1 intenta eliminar. Y los exports salen
ambiguos.

### 3.4 Detección por grabación, nunca migración automática

El formato **no es un ajuste global que reinterpreta lo que hay en disco**: se detecta por
grabación. Si existe `<dir>/<stem>/`, esa grabación es de carpeta; si existe
`<dir>/<stem>.wav|.flac`, es plana.

Las grabaciones existentes **no se mueven jamás**. Siguen listándose, abriéndose,
transcribiéndose y exportándose exactamente igual.

### 3.5 El ajuste solo afecta a lo nuevo

Sección `storage` en `config.rs`, con el patrón tipado de `hotkeys`/`webhook`/`summary`/
`audio`: `layout: "folder" | "flat"`, **por defecto `folder`**. Solo lo consulta
`create_new`. Cambiarlo no toca nada de lo ya grabado.

### 3.6 `list_recordings` escanea los dos

- Ficheros `.wav`/`.flac` en la raíz → grabaciones planas.
- Subdirectorios que contengan un audio con su mismo nombre → grabaciones de carpeta.
- Se mantiene el de-duplicado de `.wav` + `.flac` del mismo stem (una conversión
  interrumpida deja los dos), que hoy hace `dedupe_converted`.
- Un subdirectorio que no siga el patrón se ignora en silencio: la gente guarda cosas
  suyas ahí.

### 3.7 Borrado

`delete_recording` en formato de carpeta borra los hermanos conocidos y después intenta
`remove_dir` **no recursivo**. Si la carpeta tiene algo más dentro, el `remove_dir` falla y
se deja estar: mejor una carpeta vacía de más que borrarle al usuario un fichero que
había metido él.

`delete_transcript` no cambia de semántica: sigue conservando audio y marcas.

### 3.8 `reveal_recording`

En formato de carpeta, revelar **la carpeta** en vez del fichero de audio. Es lo que el
usuario quiere ver, y es la ventaja práctica de este plan.

## 4. Cambios por fichero

- **`src-tauri/src/paths.rs`** *(nuevo)*: `RecordingPaths`, `Layout`, formato del nombre.
- **`src-tauri/src/lib.rs`**: `recording_path()` → `create_new`; `list_recordings` con los
  dos escaneos; `delete_recording`, `reveal_recording`; las 11 derivaciones.
- **`src-tauri/src/whisper.rs`** (8), **`encode.rs`** (6), **`summarize.rs`** (4),
  **`export.rs`** (2), **`webhook.rs`** (2): pasan por `RecordingPaths`.
- **`src-tauri/src/import.rs`**: los importados también respetan el ajuste.
- **`src-tauri/src/config.rs`**: sección `storage`. **Sus dos `with_extension` propias
  (`config.json.part` / `.bak`) NO se tocan.**
- **`src/App.tsx`**: selector de formato en setup.

## 5. Contratos

Las rutas siguen viajando al frontend como la ruta del **audio**, igual que hoy. El
frontend no necesita saber en qué formato está nada: `RecordingPaths::for_audio` lo
resuelve en el backend.

```rust
#[tauri::command] fn get_storage_layout() -> StorageConfig;
#[tauri::command] fn set_storage_layout(config: StorageConfig) -> Result<(), String>;
```

## 6. Migración

Ninguna, y es deliberado (3.4). Convertir grabaciones existentes a carpetas queda **fuera
de alcance**: mover ficheros de los que cuelgan transcripciones, exports y marcas es una
operación destructiva que merece su propio plan con copia de seguridad y verificación.

## 7. Plan de verificación

Tests:
1. El nombre de carpeta ordena cronológicamente al ordenar por nombre.
2. `for_audio` detecta plano y carpeta correctamente, incluido un stem que existe en los
   dos sitios.
3. Los hermanos derivados coinciden con los actuales en formato plano — o sea, **el
   refactor no cambia nada del comportamiento existente**.
4. `list_recordings` lista los dos formatos mezclados, ordenados por fecha, sin duplicar.
5. Un subdirectorio ajeno no aparece como grabación.
6. `delete_recording` sobre una carpeta con un fichero extraño deja la carpeta y no revienta.
7. Todo el ciclo (grabar → codificar → transcribir → exportar) funciona en los dos formatos.

Manual:
8. Grabar en formato carpeta y comprobar el nombre en el Finder.
9. Que una grabación antigua plana siga abriéndose y re-transcribiéndose.

## 8. Riesgos y estimación

**Estimación: M**, casi todo refactor mecánico con un núcleo pequeño de diseño.

- **Alto — un sitio que se quede sin migrar.** Un `with_extension` olvidado escribe fuera
  de la carpeta y el fichero se pierde de vista. Mitigación: tras el refactor, `grep
  with_extension` sobre `src/` no debe devolver **ninguna** derivación de grabación; las
  únicas supervivientes legítimas son las dos de `config.rs`.
- **Medio — de-duplicado y `.part` huérfanos** en el formato nuevo.
- **Bajo — compatibilidad**, cubierta por el test 3.
