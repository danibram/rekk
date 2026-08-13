# Plan 09 — Almacenamiento FLAC y grabación a 24 kHz

> **Estado: implementado.** `src-tauri/src/dsp.rs` y `src-tauri/src/encode.rs`
> (nuevos), `STORAGE_SAMPLE_RATE` + diezmado en ambas ramas de
> `write_stereo_samples` + conversión en `stop_recording`/`import_recording` en
> `lib.rs`, despacho por extensión en `whisper.rs` (`read_audio_as_channel_16k_f32`,
> `audio_channels`), eventos `encode-*` en `App.tsx`. Los 6 puntos automatizables
> de §7 tienen test; 15 tests nuevos, 146 totales en verde. Ahorro medido sobre
> voz real (dos grabaciones reales del usuario montadas como L/R, 17 min):
> **103 MB/hora frente a los 691 MB/hora de hoy (−85%)**, mejor que los 160 MB/h
> que estimaba el plan. Codificar + verificar una hora ≈ 11 s en un hilo de fondo.
> Pendiente verificación manual: §7.7-7.9 (ventana real, AEC, atribución a 24 kHz).
>
> Desviaciones respecto a lo planificado:
> - **El FIR es de 133 taps, no de 13-15** (§3.2). Con ventana Blackman la
>   transición vale ~`5.5·fs/N`: 15 taps dan ~17 kHz de transición a 48 kHz, o sea
>   ninguna banda eliminada por debajo del punto de plegado. 133 taps dan plano
>   hasta 10 kHz y ≥70 dB de rechazo en los 12 kHz de Nyquist, por ~64k MAC cada
>   10 ms. Los coeficientes se diseñan una vez al construir el filtro en vez de ser
>   una constante literal, para poder reusar el mismo diseñador en la etapa de §3.6
>   con otra frecuencia de corte.
> - **La verificación previa al borrado compara todas las muestras**, no solo el
>   STREAMINFO que pedía §3.3. Medido: 0,6 s por cada 17 min, ~2 s para una hora.
>   Por ese precio no hay razón para confiar solo en una cabecera.
> - **El estado del filtro vive en el closure del callback de CPAL, no en
>   `Recorder`** (§3.2). `Recorder` está detrás del mutex `RECORDER` que
>   `stop_recording` sostiene mientras destruye el stream; alcanzarlo desde el hilo
>   de audio exigiría un lock por bloque para nada.
> - **`stop_recording` sigue devolviendo la ruta del `.wav`** y es el frontend
>   quien espera a `encode-done` para transcribir. Devolver el `.flac` sería mentir
>   si la codificación falla, y transcribir sobre el `.wav` mientras el hilo de
>   codificación está a punto de borrarlo era una carrera real.
> - **El webhook de `recording_stopped` sigue nombrando el `.wav`.** Se dispara en
>   el instante en que ese es el único fichero que existe; moverlo detrás de la
>   codificación cambiaría la semántica del plan 05 por un campo informativo.
> - **Añadido no contemplado**: barrido de `.flac.part` huérfanos al arrancar, y
>   `encode-started` lleva solo `source_path` (aún no hay ruta final que dar).

## 1. Objetivo

Bajar el coste en disco de ~691 MB/hora a ~124 MB/hora (−82%) **sin pérdida de
información**, combinando dos cambios que tocan la misma zona: reducir la tasa de
almacenamiento a 24 kHz y guardar en FLAC en vez de WAV.

### Medición real, no estimación

Sobre una grabación real de 47 min del usuario (mono 48 kHz, 260 MB), codificada con
`afconvert -d flac`. La columna estéreo extrapola ×2: siendo L=micro y R=sistema dos
fuentes independientes, la decorrelación mid/side de FLAC no aporta nada y acaba
codificando cada canal por separado.

| Formato | Medido (mono) | Estéreo (×2) | vs WAV |
|---|---|---|---|
| WAV 48 kHz (hoy) | 330 MB/h | 691 MB/h | — |
| FLAC 48 kHz | 99 MB/h | ~198 MB/h | −71% |
| **FLAC 24 kHz** | **62 MB/h** | **~124 MB/h** | **−82%** |
| FLAC 16 kHz | 45 MB/h | ~90 MB/h | −87% |

Dos conclusiones que conviene tener presentes al implementar:

- **FLAC comprime este contenido al 30%**, no al ~50% habitual, porque la grabación
  tiene poco ruido de fondo. El ruido es entropía que un códec sin pérdida debe
  almacenar bit a bit; el silencio limpio no cuesta casi nada.
- **Bajar 48→24 kHz no reduce el FLAC a la mitta**: 99 → 62 MB/h, un 37%. La banda de
  12–24 kHz de una grabación de voz es casi silencio y FLAC ya la codificaba con muy
  pocos bits. Del ahorro total, **FLAC aporta 71 puntos y los 24 kHz aportan 11**.
  Decisión tomada conscientemente: se hacen los dos, pero si algo de este plan hubiera
  que recortar, el candidato es el paso a 24 kHz, no el FLAC.

## 2. Estado actual

- `start_recording` (`lib.rs`) escribe **WAV estéreo PCM 16 bit a 48 kHz**:
  `2 canales × 2 bytes × 48000 = 192 000 B/s` ≈ **691 MB/hora**.
- `TARGET_SAMPLE_RATE = 48_000` (`lib.rs`) se usa hoy para **tres cosas distintas**:
  la config del stream de CPAL, la tasa del procesador AEC de WebRTC, la tasa de
  ScreenCaptureKit, **y** la tasa del fichero escrito. Están conflacionadas.
- `AEC_FRAME_SIZE = 480` (10 ms a 48 kHz).
- `read_wav_as_channel_16k_f32` (`whisper.rs`) lee **solo WAV** vía `hound`, con una
  rama especial de diezmado 3:1 con boxcar para 48→16 kHz, y una rama genérica de
  **interpolación lineal sin filtro antialiasing** para cualquier otra tasa.
- `wav_channels()` (`whisper.rs`) decide si hay atribución de hablante.
- `list_recordings` (`lib.rs`) saca `duration_ms` de la cabecera del WAV vía `hound`.
- `import.rs` (plan 08) convierte lo importado a WAV mono 48 kHz.
- **No hay ninguna crate de códec en el árbol de dependencias** (verificado sobre
  `Cargo.lock`).

## 3. Diseño

### 3.1 Separar tasa de captura de tasa de almacenamiento

**Esta es la decisión central del plan, y corrige lo que asumía el plan 01 §3.4.**

Aquel plan proponía cambiar `TARGET_SAMPLE_RATE` de 48 000 a 24 000 en su único punto
de origen. Eso es lo que le daba su "radio de impacto amplio" — y además es
**arriesgado por razones de hardware y de librería**:

- **CPAL / CoreAudio**: `build_input_stream` con un `StreamConfig` explícito exige que
  el dispositivo soporte esa tasa. Muchos micros USB solo ofrecen 44.1 y 48 kHz. Forzar
  24 000 puede hacer fallar la grabación en hardware perfectamente común.
- **WebRTC AudioProcessing**: sus tasas nativas son 8/16/32/48 kHz. **24 kHz no está en
  esa lista.** Que `Processor::new(24_000)` funcione no está garantizado.
- **ScreenCaptureKit**: sí acepta 24 000 (`SCStreamConfiguration.sampleRate` admite
  8000/16000/24000/48000), así que esta es la única de las tres que no da problema.

Solución: **no se toca la tasa de captura.** Se introduce una constante nueva.

```rust
/// Capture and AEC rate. Hardware-native and a WebRTC-native rate; do not change.
const TARGET_SAMPLE_RATE: u32 = 48_000;
/// Rate the recording is stored at. 24 kHz keeps 12 kHz of bandwidth — well above
/// what speech needs — and halves the file.
const STORAGE_SAMPLE_RATE: u32 = 24_000;
```

`AEC_FRAME_SIZE` sigue siendo 480 (10 ms a 48 kHz). El AEC, CPAL y ScreenCaptureKit no
se enteran de este plan. La conversión ocurre **solo en el punto de escritura**.

**Alternativa descartada — 16 kHz de almacenamiento**: es tasa nativa de WebRTC *y* la
de whisper, así que eliminaría todo remuestreo posterior, y bajaría a ~230 MB/hora en
WAV. Se descarta porque 8 kHz de ancho de banda hace la voz audiblemente apagada, y
estos ficheros son el archivo del que dependen todas las re-transcripciones futuras.
24 kHz no tiene coste perceptible y sigue reduciendo a la mitad.

**Alternativa descartada — remuestrear post-stop junto con el FLAC**: obligaría a
escribir el WAV a 48 kHz primero, doblando el pico de disco temporal justo en el caso
que este plan intenta arreglar.

### 3.2 Diezmado 2:1 en la ruta de escritura

En `write_stereo_samples`, antes de escribir, cada canal pasa de 48 kHz a 24 kHz.

**Un boxcar de 2 muestras no basta.** Es un filtro paso bajo muy pobre y el contenido
entre 12 y 24 kHz plegaría sobre la banda de voz. Como esto se escribe en el archivo
permanente, hay que hacerlo bien: **FIR de ventana sinc simétrico** (13–15 taps es
suficiente para 2:1), con corte a ~11 kHz, coeficientes precalculados como constante.

Estado del filtro: cada canal necesita su propia línea de retardo persistente entre
bloques de `AEC_FRAME_SIZE`, o habrá un click en cada frontera de bloque. Guardarla en
el `Recorder` junto al resto del estado de la grabación.

`AEC_FRAME_SIZE` es 480, par, así que cada bloque produce exactamente 240 muestras por
canal. Sin restos que arrastrar.

**Ojo con la rama no-macOS** (`write_stereo_samples`, `#[cfg(not(target_os = "macos"))]`):
consume muestra a muestra sin bloques. Debe aplicar el mismo diezmado o escribirá al
doble de tasa de la que declara la cabecera. Es best-effort y no es el objetivo del
proyecto, pero no puede quedar incoherente.

### 3.3 FLAC: codificación post-stop, nunca en el callback

El callback de audio es el único sitio donde un bloqueo produce cortes en la grabación.
No se codifica ahí.

Flujo: se sigue escribiendo **WAV a 24 kHz** durante la grabación; al terminar
`stop_recording`, un **hilo dedicado** convierte a FLAC y borra el WAV al confirmar el
éxito. Pico de disco 1.5× durante unos segundos.

Propiedad importante que esto regala: si la app muere a mitad de conversión, queda el
`.wav` y no hay `.flac`. Como todos los caminos de lectura despachan por extensión
(3.5), esa grabación simplemente se queda sin comprimir. **Degradado, no pérdida.**

El borrado del WAV solo ocurre tras verificar que el FLAC se escribió y que su
STREAMINFO declara el mismo número de muestras y canales que el WAV de origen. Un
fallo de codificación **nunca** puede destruir el original.

Eventos hacia la UI siguiendo la convención existente: `encode-started`,
`encode-done`, `encode-failed` con `{ path, ... }`.

### 3.4 Crates

- **`flacenc`** para codificar: Rust puro, sin toolchain de C, ~486k descargas,
  mantenido. Se descarta `flac-bound` porque envuelve libFLAC vía FFI y **exige CMake y
  compilador de C**, y este build ya compila whisper.cpp y webrtc desde fuente (2–4
  min); además lleva más de un año sin actualizarse.
- **`claxon`** para decodificar: `flacenc` es solo encoder. `claxon` es el decoder FLAC
  de Rust puro estándar y expone STREAMINFO, que es lo que necesita `list_recordings`.

Nivel de compresión: usar el de por defecto de `flacenc`. Los niveles altos dan un
porcentaje marginal a cambio de bastante CPU, y esto corre tras cada grabación.

### 3.5 Caminos de lectura: despacho por extensión

**Este es el grueso del trabajo, no la codificación.** Toda ruta que hoy asume WAV debe
aceptar ambos formatos:

| Punto | Hoy | Cambio |
|---|---|---|
| `read_wav_as_channel_16k_f32` (`whisper.rs`) | `hound` | Renombrar a `read_audio_as_channel_16k_f32`; despachar por extensión; rama FLAC con `claxon` que produzca el mismo `Vec<f32>` intercalado antes del remuestreo |
| `wav_channels()` (`whisper.rs`) | `hound` | Idem, renombrar a `audio_channels()` |
| `list_recordings` (`lib.rs`) | `duration_ms` de cabecera WAV | Leer STREAMINFO en FLAC; escanear **ambas** extensiones al listar el directorio |
| `delete_recording` (`lib.rs`) | borra `.wav` + hermanos | Añadir `.flac` |
| `recording_path()` (`lib.rs`) | `rek-*.wav` | Sin cambio: se graba WAV y se convierte después |
| `import.rs` (plan 08) | escribe WAV 48 kHz mono | Escribir a `STORAGE_SAMPLE_RATE` y pasar por la misma conversión a FLAC |

**Tensión de diseño que hay que nombrar**: el decoder de `import.rs` fuerza mono a
propósito, para impedir que un estéreo importado se lea como dos hablantes. Para leer
*nuestros* FLAC hace falta lo contrario, acceso por canal. Son dos requisitos opuestos
sobre formatos de entrada distintos; **no reutilizar el decoder de import para esto**.
`claxon` es la ruta correcta para los ficheros propios.

### 3.6 Remuestreo 24 kHz → 16 kHz en whisper

Efecto secundario que hay que arreglar en el mismo lote: hoy 48→16 kHz usa la rama de
diezmado 3:1 con boxcar. Con almacenamiento a 24 kHz la ratio pasa a **1.5**, que cae en
la rama genérica de **interpolación lineal sin ningún filtro antialiasing** — peor que
lo que hay hoy.

Reutilizar el FIR de 3.2 (con el corte recalculado a ~7.5 kHz) aplicándolo antes de la
interpolación. Sin esto, el plan degradaría la calidad de transcripción, que es
exactamente lo contrario de su objetivo.

### 3.7 Compatibilidad

- Las grabaciones `.wav` existentes **no se convierten**. Siguen listándose,
  abriéndose, transcribiéndose y exportándose. El despacho por extensión de 3.5 es lo
  que lo garantiza.
- Las grabaciones nuevas a 24 kHz conviven con las viejas a 48 kHz sin marca especial:
  el remuestreador ya lee la tasa de la cabecera.
- Los sidecars (`.json`, `.txt`, `.md`, `.srt`, `.vtt`) derivan del nombre con
  `with_extension`, así que funcionan igual sobre `.flac`.

## 4. Cambios por fichero

- **`src-tauri/Cargo.toml`**: `flacenc`, `claxon`.
- **`src-tauri/src/lib.rs`**: `STORAGE_SAMPLE_RATE`; `WavSpec.sample_rate`; FIR + estado
  de filtro por canal en `Recorder`; diezmado en ambas ramas de
  `write_stereo_samples`; disparo de la conversión en `stop_recording`;
  `list_recordings` y `delete_recording` con `.flac`.
- **`src-tauri/src/encode.rs`** *(nuevo)*: codificación FLAC, verificación,
  borrado del WAV, eventos.
- **`src-tauri/src/whisper.rs`**: despacho por extensión en lectura y conteo de canales;
  FIR antialiasing antes del remuestreo.
- **`src-tauri/src/import.rs`**: tasa de salida y paso por la conversión.
- **`src/App.tsx`**: escuchar los eventos de codificación; mostrar el estado sin romper
  el layout de 472 px.

## 5. Contratos

Sin comandos Tauri nuevos. Eventos nuevos:

```rust
#[derive(Serialize, Clone)]
struct EncodeEvent {
    path: String,       // ruta final .flac
    source_path: String,// .wav de origen
    bytes_before: u64,
    bytes_after: u64,
}
```

## 6. Migración

Ninguna acción sobre datos existentes. Ver 3.7.

## 7. Plan de verificación

Automatizable (tests):

1. El FIR atenúa por encima de Nyquist/2: alimentar un tono de 18 kHz a 48 kHz y
   comprobar que tras diezmar no aparece energía significativa en la banda de voz.
2. Round-trip: WAV estéreo sintético con constantes distintas en L y R → FLAC →
   decodificar → **muestras idénticas bit a bit** y canales sin cruzar.
3. Duración desde STREAMINFO igual que desde la cabecera del WAV equivalente.
4. `read_audio_as_channel_16k_f32` da el mismo resultado sobre un `.wav` y su `.flac`.
5. Un `.wav` legacy a 48 kHz sigue leyéndose y contando canales bien.
6. Un fallo de codificación deja el `.wav` intacto.

Manual (requiere GUI):

7. Grabar 1 minuto de voz normal y comprobar el tamaño final del `.flac`: **~2 MB**
   frente a los ~11.5 MB que ocupa hoy el WAV. El valor exacto depende del ruido de
   fondo (ver §1), así que trátalo como orden de magnitud, no como aserción de test.
8. Comprobar que la transcripción y la atribución siguen correctas a 24 kHz.
9. Comprobar que el AEC sigue cancelando (no se ha tocado, pero es la regresión que más
   dolería).

## 8. Riesgos y estimación

**Estimación: M.** El grueso son los caminos de lectura, no la codificación.

- **Medio — calidad del remuestreo.** Dos remuestreos en cadena (48→24 al grabar,
  24→16 al transcribir) donde antes había uno. Mitigado con el FIR de 3.2 y 3.6; es lo
  que hay que hacer bien de este plan.
- **Medio — `import.rs`.** Es el módulo más reciente y el único con `unsafe`. Tocarlo
  para cambiar la tasa de salida arriesga romper algo recién verificado.
- **Bajo — pérdida de datos.** Mitigado por 3.3: verificar antes de borrar, y el WAV
  sobrevive a cualquier fallo.
- **Bajo — velocidad de `flacenc`.** Rust puro es más lento que libFLAC, pero para una
  grabación de una hora a 24 kHz son segundos en un hilo de fondo.
