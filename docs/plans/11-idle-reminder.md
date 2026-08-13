# Plan 11 — Aviso por inactividad prolongada

> **Estado: implementado.** En `lib.rs`: `BlockLevels` (los niveles crudos viajan
> junto a los ya calculados, §3.1), `IdleState::observe` como función pura,
> `IDLE_*` en atómicos, `note_idle_block` en el callback de mic, evento
> `recording-idle` y comandos `get_idle_reminder_config` /
> `save_idle_reminder_config` / `dismiss_idle_warning`. En `config.rs`, sección
> tipada `idle_reminder` (`enabled: true`, `minutes: 10`; el umbral no se
> expone). En `App.tsx`, aviso superpuesto sobre el LCD con *keep recording* /
> *stop* y sección IDLE REMINDER en setup. Descartada la notificación del
> sistema de §3.3 (tres pasos de instalación y un permiso más para un caso que
> `show()` + `set_focus()` ya cubre) y el `set_always_on_top` temporal (lo posee
> el botón *pin* del usuario y no hay momento seguro para restaurarlo). Los 4
> tests de §7 más otros 5; 167 totales en verde. Pendiente verificación manual:
> §7.5 y §7.6 (requieren la ventana real y una sala en silencio).

## 1. Objetivo

Cuando lleve mucho rato sin haber ni voz ni audio de sistema, traer la ventana al frente y
preguntar si se quiere parar. Evita el caso clásico de la grabadora: terminar la reunión,
olvidarse, y descubrir tres horas de silencio grabado y transcrito.

## 2. Estado actual

- `write_stereo_samples` calcula `mic_peak`/`mic_rms` y `sys_peak`/`sys_rms` por bloque y
  los emite en `audio-meter` unas veces por segundo. La materia prima ya existe.
- **`PAUSED` ya se contempla**: el reloj efectivo es `effective_elapsed_ms`.
- La ventana se oculta al cerrar en vez de morir (plan 07), y el tray puede mostrarla.
- **No hay plugin de notificaciones instalado.**
- **WebRTC no aporta detección de voz**: verificado sobre `stats.rs` de
  `webrtc-audio-processing` 2.1.0, que solo expone métricas de eco (ERL, ERLE,
  verosimilitud de eco residual, retardo). No hay flag de actividad vocal que reutilizar.

## 3. Diseño

### 3.1 Medir sobre la señal cruda, no la procesada

**Esta es la trampa principal del plan.** Los niveles que hoy alimentan `audio-meter`
salen de `processed_mic`, es decir después del AEC **y ahora también después del control
de ganancia adaptativo**. Ese AGC sube hasta 50 dB cuando la entrada es floja: durante un
silencio real amplifica el ruido de sala hasta cerca de su techo, de modo que un detector
de silencio que mire esa señal **no vería nunca silencio**.

El detector debe mirar `raw_mic` (antes del AEC y del AGC) y las muestras de sistema tal
como llegan de ScreenCaptureKit. Requiere pasar esos niveles crudos junto a los ya
calculados, o calcularlos aparte en el mismo sitio.

No hace falta cambiar lo que muestra la UI: los medidores están bien como están, esto es
una señal distinta para un propósito distinto.

### 3.2 Detector

Energía con histéresis, no un VAD. No hace falta precisión: la pregunta no es "¿hay
alguien hablando ahora?" sino "¿ha pasado algo en los últimos diez minutos?".

- Umbral por RMS crudo, con un valor por defecto conservador. Errar hacia **no avisar**:
  un aviso falso durante una reunión de verdad es mucho peor que no avisar.
- Cualquiera de los dos canales por encima del umbral reinicia el contador.
- Estar en pausa **congela** el contador; no avisar de algo que el usuario ya sabe.
- Estado en `once_cell`/atómicos como el resto (`MIC_ENABLED`, `PAUSED`…), reiniciado en
  `start_recording`.

### 3.3 Qué hace al saltar

1. Traer la ventana al frente: `show()` + `set_focus()` + `set_always_on_top(true)`
   temporal, ya que puede estar oculta en el tray.
2. Emitir un evento para que la UI muestre un aviso claro con dos acciones: **parar** o
   **seguir grabando**.
3. Opcionalmente una notificación del sistema, para cuando la app está en otro espacio.
   Requiere `tauri-plugin-notification` con sus TRES pasos de instalación
   (`Cargo.toml`, npm, `capabilities/default.json`). **Evaluar si merece la pena**: traer
   la ventana al frente puede ser suficiente y evita una dependencia y un permiso más.

**Nunca parar automáticamente.** Destruir una grabación en curso por una heurística es
peor que el problema que resuelve. Si el usuario ignora el aviso, se sigue grabando.

### 3.4 No dar la lata

Tras avisar una vez, no volver a avisar hasta que haya habido actividad de nuevo, o como
mínimo con un intervalo creciente. Un aviso cada diez minutos durante una grabación larga
y deliberadamente silenciosa (grabar una sala vacía, por ejemplo) convertiría la función
en una razón para desactivarla.

Elegir uno y justificarlo: "solo una vez por racha de silencio" es lo más simple y
probablemente suficiente.

### 3.5 Configuración

Sección propia en `config.rs`, siguiendo el patrón tipado de `hotkeys`/`webhook`/`summary`:
activado (por defecto sí), minutos de silencio (por defecto 10), y umbral si se decide
exponerlo — probablemente mejor no exponerlo y ajustarlo bien.

UI en el drawer de setup, junto a las secciones existentes.

## 4. Cambios por fichero

- **`src-tauri/src/lib.rs`**: niveles crudos disponibles para el detector; estado del
  detector; disparo del aviso; comando para posponer/seguir; foco de ventana.
- **`src-tauri/src/config.rs`**: sección nueva tipada.
- **`src/App.tsx`**: escucha del evento, aviso con acciones parar/seguir, sección en
  setup.

## 5. Contratos

```rust
#[derive(Serialize, Clone)]
struct IdleWarning {
    silent_ms: u64,
    elapsed_ms: u128,   // duración total de la grabación, para dar contexto
}
```

Evento `recording-idle`. Comando para descartar el aviso y reiniciar el contador.

## 6. Migración

Ninguna: config nueva con valores por defecto, grabaciones no afectadas.

## 7. Plan de verificación

Tests (el detector debe ser una función pura sobre una secuencia de niveles):
1. Silencio continuo durante el umbral dispara exactamente una vez.
2. Un pico por encima del umbral reinicia el contador.
3. La pausa congela el contador.
4. Tras avisar, no se repite hasta que hay actividad.

Manual:
5. Grabar en silencio con el umbral bajado a 1 minuto y comprobar que la ventana viene al
   frente estando oculta en el tray.
6. Comprobar que **con el AGC activo** una sala en silencio se detecta como silencio —
   esta es la verificación que valida §3.1 y la que fallaría si se midiera la señal
   procesada.

## 8. Riesgos y estimación

**Estimación: S**, si se resuelve bien §3.1.

- **Alto — medir la señal equivocada.** Con el AGC amplificando el silencio, un detector
  sobre la señal procesada no dispara nunca y la función parece funcionar en tests pero
  no en la vida real.
- **Medio — falsos positivos.** Una pausa larga y legítima en una reunión que trae la
  ventana al frente es intrusivo. Por eso el umbral por defecto es generoso y el aviso no
  se repite.
- **Bajo — foco de ventana.** `show()`/`set_focus()` sobre una ventana oculta en el tray
  no está verificado con esta configuración (`decorations: false`, `transparent: true`).
