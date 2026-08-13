# Plan 10 — Gestión de modelos y re-proceso de transcripciones

> **Estado: implementado.** En `whisper.rs`: presets `large-v3-turbo` y
> `large-v3-turbo-q5_0`, `ModelStatus.imported`, `scan_imported`/`statuses_in`,
> `delete_model`, `import_model` (magic GGML), `fallback_model`, `evict_matching`
> y `DOWNLOADING_MODEL`. En `lib.rs`: comandos `delete_model` e `import_model`
> (ambos `async` + `spawn_blocking`); en `config.rs`, `set_active_model`. En
> `App.tsx`: botón `del` con confirmación en línea por fila, "+ import .bin…" y
> selector de modelo junto a REDO. Los 5 puntos automatizables de §7 tienen test;
> 9 tests nuevos, 158 totales en verde. Pendiente verificación manual: §7.6 y
> §7.7 (requieren la ventana real y descargas de varios GB).
>
> Desviaciones respecto a lo planificado:
> - **Los presets nuevos van en orden de tamaño, no junto a `large-v3`**: la
>   lista se lee como "cuánto disco cuesta esto". Nombres y tamaños verificados
>   con `HEAD` contra Hugging Face: `ggml-large-v3-turbo.bin` = 1 624 555 275 B
>   (1,62 GB, no los ~1,6 GB "redondos" del plan) y
>   `ggml-large-v3-turbo-q5_0.bin` = 574 041 195 B (574 MB, coincide).
> - **Los ids de los modelos importados llevan el prefijo `custom:`** en vez de
>   derivarse a secas del nombre de fichero (§3.3): un fichero `small.bin` daría
>   el id `small`, que ya es de un preset. Además `model_path` los resuelve
>   escaneando el directorio, no concatenando el id a la ruta — un id llega del
>   frontend y `custom:../../algo` acabaría en un `remove_file` fuera del
>   directorio de modelos.
> - **La confirmación de borrado es en línea** (el botón pasa a "sure?"), no un
>   diálogo: 00-CONTEXT.md descarta modales en una ventana de 472 px.
> - **`delete_model` devuelve `()` como dice §5**, así que el frontend relee
>   `get_config` después para enterarse del modelo reasignado.

## 1. Objetivo

Poder **borrar** modelos descargados, **añadir** modelos que no están en la lista fija, y
**re-procesar** una transcripción eligiendo modelo explícitamente en vez de depender del
que esté activo.

## 2. Estado actual

- `MODELS` (`whisper.rs:26`) es una lista fija de 5 presets: `tiny`, `base`, `small`,
  `medium`, `large-v3`. **No incluye `large-v3-turbo`**, que es ~8× más rápido que
  `large-v3` con calidad prácticamente equivalente para transcripción — el hueco más
  llamativo de la lista.
- Existen `download_model` y `cancel_model_download`. **No existe borrar.** Un modelo
  ocupa entre 78 MB y 3,1 GB y la única forma de recuperar el espacio es ir al Finder.
- `CACHED_MODEL` (`whisper.rs`) mantiene un `WhisperContext` cargado en memoria,
  reemplazado solo cuando cambia el id pedido.
- Re-transcribir existe: `runTranscribe(activeFile)` y el cambio de idioma re-lanza
  (`App.tsx`). Lo que **no** existe es elegir el modelo para esa pasada concreta: usa
  `activeModel`, así que hay que cambiarlo en setup y volver al drawer.
- `transcribe` hace read-merge-write del sidecar y preserva `marks`; el plan 06 marca
  `summary.stale = true` al re-transcribir.

## 3. Diseño

### 3.1 Borrar un modelo

Comando nuevo `delete_model(model_id)`. Tres trampas que hay que resolver, y son la parte
real de este punto:

1. **El modelo puede estar cargado en `CACHED_MODEL`.** Borrar el fichero no invalida el
   contexto en memoria: la app seguiría transcribiendo con un modelo que la UI muestra
   como no descargado. Hay que **desalojar la caché** si el id coincide.
2. **El modelo puede ser el activo** (`config.whisper.model`). Tras borrarlo, la config
   apunta a un fichero que no existe y la siguiente transcripción falla con un error
   confuso. Hay que reasignar `activeModel` a otro modelo descargado, o dejarlo vacío y
   que la UI lo pida.
3. **Puede haber una descarga en curso** de ese mismo id. Borrar a mitad deja un `.part`
   huérfano. Comprobar `DOWNLOAD_IN_FLIGHT` y rechazar con un mensaje claro.

Confirmación en la UI antes de borrar: es una acción destructiva de hasta 3 GB que se
recupera solo volviendo a descargar.

### 3.2 Ampliar la lista de presets

Añadir a `MODELS`:

- **`large-v3-turbo`** (`ggml-large-v3-turbo.bin`, ~1,6 GB) — la incorporación que más
  valor aporta: velocidad de `medium`, calidad cercana a `large-v3`.
- **`large-v3-turbo-q5_0`** (~574 MB) — cuantizado, para quien no quiera 1,6 GB.

Se descargan del mismo repo que los actuales, así que no hace falta tocar la URL base.
Verificar los nombres de fichero exactos contra el repo antes de darlos por buenos; un
preset con nombre equivocado produce un 404 al descargar y no se detecta hasta que
alguien lo intenta.

### 3.3 Importar un modelo propio

Para modelos que no están en la lista (cuantizados, afinados, `*.en`): elegir un `.bin`
del disco y copiarlo al directorio de modelos.

- **Validar antes de copiar**: los ficheros GGML empiezan por un magic conocido. Un
  `.bin` cualquiera copiado al directorio se mostraría como modelo y reventaría al
  cargarlo. Leer los primeros bytes y rechazar lo que no sea GGML.
- Los presets se identifican por `id`; un modelo importado necesita un id derivado del
  nombre de fichero. Hay que evitar colisiones con los presets.
- `model_statuses()` hoy itera sobre `MODELS`. Debe además escanear el directorio y
  listar los `.bin` que no correspondan a ningún preset, marcándolos como importados.
- `ModelStatus` gana un campo para distinguirlos; los importados no muestran tamaño
  esperado (no lo conocemos) ni barra de descarga.
- Reutilizar `tauri-plugin-dialog`, ya instalado por el plan 08.

### 3.4 Re-procesar eligiendo modelo

`transcribe_recording` ya acepta `model: Option<String>`, así que el backend no cambia.
Es un cambio de UI: en el drawer de transcripción, junto al botón REDO existente, un
selector de modelo que por defecto muestre el usado en la última pasada — que el sidecar
ya guarda en `TranscriptDoc.model`.

Que el desplegable liste **solo los modelos descargados**: ofrecer uno ausente lleva a un
error evitable.

**No** cambiar `config.whisper.model` al re-procesar: elegir un modelo para una pasada
concreta no es lo mismo que cambiar el modelo por defecto de la app.

### 3.5 Fuera de alcance, y por qué

**Re-proceso en lote** (varias grabaciones de golpe): tentador, pero las pasadas deben
ser secuenciales — el plan 01 §3.6 descartó la concurrencia sobre el backend Metal — y
una cola larga necesita progreso por elemento, cancelación parcial y recuperación ante
fallo a mitad. Es un plan propio, no un añadido a este.

## 4. Cambios por fichero

- **`src-tauri/src/whisper.rs`**: presets nuevos; `delete_model`; desalojo de
  `CACHED_MODEL`; `model_statuses` escaneando importados; validación de magic GGML;
  `ModelStatus` con campo de importado.
- **`src-tauri/src/lib.rs`**: comandos `delete_model` e `import_model` registrados;
  reasignación de `config.whisper.model` cuando se borra el activo.
- **`src/App.tsx`**: botón de borrar por fila de modelo con confirmación; botón de
  importar; selector de modelo junto a REDO.

## 5. Contratos

```rust
#[tauri::command] async fn delete_model(model_id: String) -> Result<(), String>;
#[tauri::command] async fn import_model(source_path: String) -> Result<ModelStatus, String>;
```

Ambos `async`: tocan disco y pueden mover gigabytes. Un comando síncrono congelaría la
ventana — el mismo fallo que tenía `download_model` hasta hoy.

## 6. Migración

Ninguna. Los presets nuevos aparecen como no descargados; los modelos ya en disco siguen
funcionando igual.

## 7. Plan de verificación

Tests:
1. Borrar el modelo cargado desaloja `CACHED_MODEL`.
2. Borrar el modelo activo reasigna la config a otro descargado.
3. Borrar con una descarga en vuelo del mismo id se rechaza.
4. Un fichero que no es GGML se rechaza al importar.
5. `model_statuses` lista importados y presets sin duplicar ni colisionar ids.

Manual:
6. Descargar, borrar y comprobar el espacio recuperado.
7. Re-procesar con un modelo distinto y ver que `marks` sobreviven y `summary` queda
   marcado obsoleto.

## 8. Riesgos y estimación

**Estimación: M.**

- **Medio — borrar el modelo en uso.** Es la trampa central; sin desalojar la caché el
  fallo es silencioso y confuso.
- **Bajo — nombres de fichero de los presets nuevos.** Verificables de antemano.
- **Bajo — modelos importados.** Aislados tras la validación de magic.
