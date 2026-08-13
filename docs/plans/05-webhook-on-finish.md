# 05 — Webhook al terminar (POST configurable)

> **Estado: implementado.** `src-tauri/src/webhook.rs` (nuevo: cola con hilo dedicado,
> `build_payload`, reintentos con backoff, comandos `get_webhook_config`,
> `save_webhook_config`, `test_webhook`, `resend_webhook`), sección `webhook` tipada en
> `config.rs` (junto a `validate_webhook_url`/`validate_webhook_config`), badge en la
> topbar + sección `WEBHOOK` en Setup + botón "↻" por fila en Files en `App.tsx`.
> 37 tests nuevos (24 en `webhook.rs`, 13 en `config.rs`) — 84 en total pasando
> (`cargo test --lib`). Pendiente verificación manual (§7 del plan): los pasos que
> requieren un receptor HTTP real (n8n local, un servidor caído a mitad de reintentos)
> y confirmar a simple vista el badge/pulso en la ventana real.
>
> **02 (sidecar) ya estaba implementado** cuando se construyó este plan, así que la
> degradación de §6 ("sin `segments[]` reales si 05 va antes que 02") no aplicó:
> `metadata_and_segments` lleva `start`/`end`/`speaker` reales desde el primer commit,
> sin ocultar la opción en el `<select>`.
>
> Desviaciones respecto a lo planificado:
> - **`text`/`segments` en el payload cuando el scope los pide pero no hay datos aún**
>   (evento `recording_stopped`): se manda la clave con `null` (texto) o `[]`
>   (segmentos) en vez de omitirla — es la lectura literal del paréntesis de §5.2
>   ("no se manda `text: null` salvo que de verdad no haya transcript aún"), que solo
>   `metadata_only` omite la clave por completo.
> - **`resend_webhook` no exige `enabled: true`**: es una acción manual y explícita del
>   usuario sobre una fila de Files, no un disparador automático más — sí sigue exigiendo
>   una URL configurada y válida, porque hace una petición de red real.
> - **Sin `url` crate**: `validate_webhook_url` parsea `scheme://host` a mano (split en
>   `://` + primer separador de host) en vez de añadir una dependencia nueva solo para
>   extraer el host — el plan no pedía la crate explícitamente y el parseo necesario es
>   mínimo.
>
> Depende del contrato compartido en `00-CONTEXT.md`. Si el plan `02` (sidecar) no está
> implementado todavía, este plan degrada a un payload sin `segments[]` reales (ver §6).

## 1. Objetivo

Permitir que, de forma explícitamente opt-in, Rekk haga un `POST` HTTP con los datos de
una grabación/transcripción a una URL configurable por el usuario, sin bloquear ningún
hilo de audio ni de UI, y sin que sea posible activarlo por accidente.

## 2. Estado actual

- **No existe ningún mecanismo de red saliente en el código hoy.** `ureq` está en
  `Cargo.toml` (`src-tauri/Cargo.toml:35`) con feature `tls` pero **no se usa en ningún
  fichero `.rs`** — es una dependencia declarada y no consumida.
- **No existe persistencia de configuración de ningún tipo.** Se comprobó explícitamente
  lo que pedía el brief: el modelo activo (`activeModel`, `App.tsx:124`) y el idioma
  (`lang`, `App.tsx:103`) son `useState` con valor por defecto (`"small"`, `"es"`) que se
  pierden al cerrar la app — no hay `localStorage`, no hay fichero de config, no hay
  comando Tauri de settings. **Esto corrige una premisa del brief**: no hay un patrón
  existente de guardado a imitar; este plan tiene que crear el primero.
- El directorio de modelos vive en `dirs::data_dir()/io.dbr.rekk/models`
  (`whisper.rs:129-135`, resuelve a `~/Library/Application Support/io.dbr.rekk/models`).
  El directorio de grabaciones vive en `dirs::audio_dir().or(document_dir)/Rek`
  (`lib.rs:759-766`, resuelve a `~/Music/Rek` en la mayoría de instalaciones). **Esto
  también corrige `00-CONTEXT.md`**, que afirma que grabaciones y modelos comparten
  raíz — no la comparten. El fichero de config de este plan debe ir junto a `models/`
  (`dirs::data_dir()/io.dbr.rekk/`), no junto a las grabaciones.
- `transcribe_recording` (`lib.rs:361-382`) ya usa el patrón
  `tauri::async_runtime::spawn_blocking` para no bloquear el runtime async con trabajo
  pesado de CPU — es el precedente a seguir para no bloquear con I/O de red también.
- `whisper::transcribe` (`whisper.rs:284-418`) emite `transcript-done` (`whisper.rs:403-410`)
  y escribe siempre el `.txt` (`whisper.rs:400-401`). El sidecar `.json` del contrato
  compartido **no existe todavía** — es responsabilidad del plan `02`. Hoy,
  `set_segment_callback_safe` (`whisper.rs:342-359`) calcula `start`/`end` por segmento
  pero **los descarta**: `segments_buf` solo guarda `String` de texto
  (`whisper.rs:334,356-358`). Si el plan `05` se implementa antes del `02`, el payload
  "con segmentos" no puede llevar `start`/`end` reales — solo texto plano concatenado.
  Lo documento en §6 como degradación, no lo finjo resuelto.
- El drawer `setup` (`App.tsx:850-991`) tiene tres secciones (`PERMISSIONS`,
  `WHISPER MODELS`, `PATHS`) con clases CSS reutilizables: `.setup-section`,
  `.setup-section-title`, `.setup-row`, `.setup-key`, `.setup-val`, `.setup-btn`,
  `.setup-btn.danger`, `.setup-hint`, `.setup-row-actions` (`App.css:1000-1109`). No
  existen todavía clases para `<input type="text">`, toggles on/off, ni `<select>` — hay
  que añadirlas.
- `src-tauri/capabilities/default.json` no tiene ningún permiso de red porque no hay
  plugin de red instalado. `ureq` hace sockets crudos desde el proceso Rust, no pasa por
  el sistema de permisos de Tauri (eso solo aplica a plugins como
  `tauri-plugin-http`/`fetch` desde JS). **No hace falta tocar `capabilities/default.json`
  para este plan.**
- `Entitlements.plist` solo declara `com.apple.security.device.audio-input`; no hay
  `com.apple.security.app-sandbox`, así que la app no está sandboxed y no necesita
  `com.apple.security.network.client` para hacer peticiones salientes.

## 3. Diseño

### 3.1 El blindaje local-first (lo más importante de este plan)

Reglas no negociables:

1. **Desactivado por defecto.** El campo `enabled` del config por defecto es `false`.
   Ningún POST sale nunca sin que el usuario lo active explícitamente en Setup.
2. **Indicador visible permanente cuando está activo**, no solo dentro del drawer
   `setup`. Se añade un botón/badge en la topbar (mismo patrón que `.pin-btn` en
   `App.tsx:632-667`, ver `.ctl`/`.pin-btn.on` en `App.css`) visible en el estado
   `drawer === "closed"` — el usuario debe verlo sin tener que abrir nada. Tooltip:
   "webhook activo · el transcript sale de esta máquina". Alternativa descartada:
   mostrarlo solo dentro de `setup` → descartada porque el drawer se cierra la mayor
   parte del tiempo y el usuario olvidaría que está activo.
3. **Aviso de texto explícito en Setup**, no un checkbox suelto. Encabezando la sección
   nueva `WEBHOOK`, un párrafo con la clase `.setup-hint` (ya existe, `App.css:1065`)
   reforzado a rojo/warn (reusar patrón `.setup-btn.danger`, `App.css:1054-1064`, para el
   color): *"Cuando está activo, el contenido de tus grabaciones sale de esta máquina
   hacia la URL que configures. Es la única función de Rekk que hace esto."*
4. **HTTPS por defecto; HTTP solo a destinos locales.** Ver §3.4.
5. **El "enviar prueba" es obligatorio para depurar** sin arriesgar datos reales — usa un
   payload sintético, nunca una grabación real (ver §3.5).

### 3.2 Disparador: ¿parar grabación, terminar transcripción, o ambos?

**Recomendación: por defecto, solo `transcript_done`.** Configurable a `recording_stopped`,
`transcript_done` o `both` vía un `<select>` en Setup.

Razonamiento: en `recording_stopped` no existe todavía transcripción ni sidecar rico —
solo metadatos crudos (`RecordingStopped { path, duration_ms }`, `lib.rs:94-98`). Un
webhook a n8n/Zapier casi siempre quiere el texto para hacer algo útil (crear nota en
Obsidian, ficha en CRM, etc.). Disparar en `transcript_done` da el payload completo en un
solo POST. Se deja `recording_stopped` como opción para quien quiera un aviso
("empezó/terminó una llamada") sin importarle el contenido, y `both` para quien quiera
las dos notificaciones (dos payloads distintos, ver §5.2). Alternativa descartada:
disparar siempre en ambos sin opción → descartada porque duplica tráfico saliente sin
que el usuario lo pida, violando el principio de minimizar lo que sale por defecto.

### 3.3 Payload: contenido configurable, no todo-o-nada

Dos ejes independientes, ambos en Setup:

- **Disparador** (§3.2): cuándo se envía.
- **Contenido** (`payload_scope`): `metadata_only` | `metadata_and_text` |
  `metadata_and_segments`. Por defecto: **`metadata_only`**.

Razonamiento del default: el toggle maestro ya es opt-in para "algo sale de la máquina",
pero el contenido exacto es un segundo grado de decisión — un usuario puede querer que
n8n reciba solo "grabación de 34 min terminada, modelo small, es" para triggear un flujo
que *luego* pida el texto bajo otra condición, sin que el texto viaje por defecto en cada
webhook. `metadata_and_text` manda el `.txt` plano completo. `metadata_and_segments`
manda el array `segments[]` del sidecar (con `speaker`/`start`/`end` si el plan `02` ya
existe; si no, ver degradación en §6). Alternativa descartada: un único booleano
"incluir transcript" → descartada porque colapsa dos decisiones distintas (¿aviso o
contenido?) en una, y porque `segments` con timestamps es útil para integraciones
distintas a "solo el texto" (p.ej. Obsidian con enlaces a instantes).

### 3.4 Transporte: `ureq` en hilo dedicado, no en el hilo del recorder ni del runtime async

- **Hilo dedicado, con cola, arrancado una vez en `run()`.** Un `std::sync::mpsc::Sender<WebhookJob>`
  global (mismo patrón `once_cell::sync::Lazy` que `RECORDER`, `lib.rs:40`) y un hilo
  `std::thread::spawn` que hace `for job in receiver { ... }` consumiendo secuencialmente.
  `stop_recording` y `whisper::transcribe` solo hacen `sender.send(job)` — no bloquean.
  Alternativa descartada: `tauri::async_runtime::spawn_blocking` por cada envío (como hace
  `transcribe_recording`, `lib.rs:377-380`) → descartada porque un hilo dedicado con cola
  da *serialización* de reintentos gratis (no hay dos POSTs a la vez con backoff
  solapado) y sobrevive aunque el comando que lo disparó (`stop_recording`) ya haya
  devuelto su `Result` a la UI.
- **Timeouts fijos, no configurables en UI** (para no llenar la pantalla de 472×240 de
  inputs): `Agent` de `ureq` con `.timeout_connect(Duration::from_secs(5))` y
  `.timeout(Duration::from_secs(20))` total.
- **HTTPS obligatorio salvo destino local.** `save_webhook_config` valida el `url` en
  Rust antes de guardar: si el scheme es `http` y el host **no** es `localhost`,
  `127.0.0.1`, `::1`, o no cae en rangos privados (`10.0.0.0/8`, `172.16.0.0/12`,
  `192.168.0.0/16`), se rechaza con error explicado en la UI ("HTTP solo permitido a
  destinos locales; usa HTTPS para destinos remotos"). Justificación: n8n/Ollama/servicios
  self-hosted en `localhost` son un caso de uso real y frecuente citado en el propio
  encargo; exponer un transcript por HTTP plano a un host de Internet es el tipo de fuga
  que este proyecto existe para evitar. Alternativa descartada: exigir HTTPS siempre →
  descartada porque bloquea el caso n8n-local sin TLS, que es el caso de uso principal.
  Alternativa descartada: permitir HTTP a cualquier host → descartada, viola local-first.
- **Cabecera de autenticación**: un solo campo de texto "Authorization header" (valor
  completo, p.ej. `Bearer xxx`) enviado tal cual si no está vacío. No se modela una lista
  de cabeceras custom arbitrarias — un solo campo cubre el 95% de integraciones (n8n,
  Zapier, webhooks genéricos) sin añadir una UI de pares clave/valor a una ventana de
  472px de ancho. Alternativa descartada: editor de headers arbitrarios → descartada por
  espacio y porque añade superficie de error (headers duplicados, mal formados) sin buyer
  claro dado el tamaño de la ventana.
- **Límite de tamaño de payload**: constante `MAX_PAYLOAD_BYTES = 2_000_000` (2 MB). Si el
  JSON serializado supera el límite (transcript muy largo en `metadata_and_text` /
  `metadata_and_segments`), se trunca el campo `text`/`segments` y se añade
  `"truncated": true` al payload en vez de fallar el envío o mandar un payload gigante sin
  avisar. Un transcript de 2 h son ~15-20k palabras de texto (~100-150 KB) — el límite de
  2 MB es generoso pero protege contra casos patológicos (grabaciones de muchas horas,
  modelos con salida repetitiva). Alternativa descartada: no truncar y dejar que falle
  el POST por tamaño en el lado del servidor → descartada porque el fallo sería opaco y
  tardío (después de 20s de timeout) en vez de inmediato y explicado.

### 3.5 Fallos de red: reintentos simples, sin cola persistente en disco

- **3 intentos**: inmediato, luego a los 5 s, luego a los 30 s. Si el tercero falla, se
  abandona ese job y se emite `webhook-status` con `outcome: "failed"` a la UI (toast +
  entrada en un log corto dentro de Setup, ver §5.3).
- **Sin cola persistente en disco entre arranques.** Recomendación explícita por
  simplicidad, pidiéndolo el propio brief: si la app se cierra a mitad de los reintentos,
  el job se pierde. Compensación: el sidecar (`.json`, y el `.txt` siempre) queda en disco
  de todas formas, así que nada del *contenido* se pierde — solo la notificación. Se añade
  un comando `resend_webhook(path)` (§5.1) que reconstruye el payload desde el sidecar/
  `.txt` de una grabación ya existente y lo reencola manualmente desde el drawer de
  ficheros ("↻ reenviar webhook" junto a los botones existentes de esa fila, ver
  `App.tsx:775-795` para el patrón de acciones por fila). Esto da recuperación manual sin
  la complejidad de una cola en disco con deduplicación/expiración. Alternativa
  descartada: persistir la cola en un fichero (`webhook-queue.json`) y reintentar al
  siguiente arranque → descartada porque añade estado a reconciliar (¿qué pasa si el
  fichero al que apuntaba se borró entretanto?, ¿cuántos reintentos ya se gastaron?) por
  un beneficio marginal dado que `resend_webhook` ya cubre el caso real.

### 3.6 Dónde vive la configuración

Nuevo módulo `src-tauri/src/config.rs`, nuevo fichero
`dirs::data_dir()/io.dbr.rekk/config.json` (mismo directorio raíz que `models/`, **no**
el de grabaciones — ver corrección en §2). Se diseña como un `AppConfig` único con
secciones, no un fichero por feature, precisamente para que el plan `07` (atajos) añada
su sección `hotkeys` sin crear un segundo mecanismo de persistencia:

```jsonc
// dirs::data_dir()/io.dbr.rekk/config.json
{
  "version": 1,
  "webhook": { /* WebhookConfig, ver §5.1 */ },
  "hotkeys": null   // reservado para el plan 07; #[serde(default)] en el struct
}
```

Lectura/escritura: `load_config() -> AppConfig` (si el fichero no existe o no parsea,
devuelve `AppConfig::default()` — nunca falla el arranque de la app por un config.json
corrupto) y `save_config(&AppConfig)` que hace *read-modify-write* de todo el fichero
(cada comando de guardado lee el fichero, sustituye solo su sección, escribe el fichero
completo) para que guardar `webhook` nunca borre `hotkeys` guardado por otro comando, y
viceversa. Estado en memoria: `static CONFIG: Lazy<Mutex<AppConfig>>` cargado una vez al
arrancar `run()`, igual que `RECORDER`/`MIC_ENABLED` — evita releer disco en cada envío.

## 4. Cambios por fichero

- **`src-tauri/Cargo.toml`**: sin cambios (ureq y serde_json ya están).
- **`src-tauri/src/config.rs`** *(nuevo)*: `AppConfig`, `WebhookConfig`, `load_config`,
  `save_config`, `static CONFIG: Lazy<Mutex<AppConfig>>`, `validate_webhook_url`.
- **`src-tauri/src/webhook.rs`** *(nuevo)*: `WebhookJob`, `static WEBHOOK_TX: Lazy<Sender<WebhookJob>>`,
  hilo consumidor (`spawn_webhook_worker(app: AppHandle)` llamado desde `run()`),
  `build_payload(...)`, `post_with_retry(...)`, `enqueue_if_enabled(trigger, ...)`.
- **`src-tauri/src/lib.rs`**:
  - `run()` (`lib.rs:960-987`): llamar `config::load_config()` al arranque y
    `webhook::spawn_webhook_worker(app.handle().clone())`; registrar los 3 comandos
    nuevos en `invoke_handler!`.
  - `stop_recording` (`lib.rs:273-305`): tras finalizar el WAV, llamar
    `webhook::enqueue_if_enabled(Trigger::RecordingStopped, &path, duration_ms, None)`.
- **`src-tauri/src/whisper.rs`**:
  - `transcribe` (`whisper.rs:284-418`): tras escribir `.txt` y emitir `transcript-done`
    (`whisper.rs:400-410`), llamar
    `webhook::enqueue_if_enabled(Trigger::TranscriptDone, path, ..., Some(&result))`.
  - **Nota de dependencia con el plan `02`**: cuando ese plan exista, debe pasar aquí el
    sidecar completo (con `segments[].start/end/speaker` y `marks[]`) en vez de solo
    `TranscriptResult`; hasta entonces, `metadata_and_segments` degrada a texto plano
    (ver §6).
- **`src/App.tsx`**:
  - Nuevo estado: `webhookConfig`, `webhookLog` (últimos N resultados), `webhookTesting`.
  - Carga inicial: `invoke("get_webhook_config")` en el `useEffect` de montaje (junto a
    `setup_status`).
  - Nuevo `listen("webhook-status", ...)` para toasts + log.
  - Badge en topbar (junto a `.pin-btn` de AEC/pin, `App.tsx:632-667`) visible cuando
    `webhookConfig.enabled`.
  - Nueva sección `WEBHOOK` en `drawer === "setup"` (tras `WHISPER MODELS`, antes de
    `PATHS`, `App.tsx:982`): toggle enabled, input URL, select disparador, select
    contenido, input Authorization, botón "▶ enviar prueba".
  - Botón "↻ reenviar webhook" por fila en `drawer === "files"` (junto a los existentes,
    `App.tsx:775-795`), llama `invoke("resend_webhook", { path })`.
- **`src/App.css`**: nuevas clases `.setup-input`, `.setup-select`, `.setup-toggle`
  (siguiendo la paleta/variables ya definidas en `:root`, `App.css:3-…`), y un
  `.webhook-badge` para la topbar.
- **`src-tauri/capabilities/default.json`**: sin cambios (§2).

## 5. Contratos

### 5.1 Comandos Tauri

```rust
#[derive(Serialize, Deserialize, Clone)]
struct WebhookConfig {
    enabled: bool,                 // default false
    url: String,                   // default ""
    trigger: Trigger,              // "recording_stopped" | "transcript_done" | "both"
    payload_scope: PayloadScope,   // "metadata_only" | "metadata_and_text" | "metadata_and_segments"
    auth_header: Option<String>,   // valor literal, p.ej. "Bearer xxx"
}

#[tauri::command] fn get_webhook_config() -> WebhookConfig;
#[tauri::command] fn save_webhook_config(config: WebhookConfig) -> Result<(), String>;
// valida url (esquema/host, ver §3.4) antes de persistir; error legible en el `Err`.

#[tauri::command] fn test_webhook(config: WebhookConfig) -> Result<TestWebhookResult, String>;
// usa la config *tal como está en el formulario*, sin exigir guardado previo, con un
// payload sintético (no lee ninguna grabación real). Bloquea hasta 20s (timeout) — se
// llama desde un botón, no desde el hilo de audio, así que no hay problema en esperarlo
// vía spawn_blocking en el comando (patrón de transcribe_recording, lib.rs:377).

struct TestWebhookResult { status_code: u16, latency_ms: u64 }

#[tauri::command] fn resend_webhook(path: String) -> Result<(), String>;
// reconstruye el payload desde <path>.json (si existe) o <path>.txt + metadatos del WAV,
// lo encola igual que un trigger automático.
```

### 5.2 Payload (JSON del POST)

```jsonc
{
  "event": "recording_stopped" | "transcript_done",
  "app": "rekk",
  "app_version": "0.1.0",
  "recording": {
    "audio": "rek-20260811-103000.wav",
    "created_at": "2026-08-11T10:30:00Z",
    "duration_ms": 1834000,
    "model": "small",            // null si event == "recording_stopped"
    "language": "es",            // null si event == "recording_stopped"
    "channels": { "mic": true, "system": true }
  },
  "text": "…",                    // solo si payload_scope incluye texto
  "segments": [ { "index": 0, "start": 12.34, "end": 15.02, "speaker": null, "text": "…" } ],
  // solo si payload_scope == "metadata_and_segments"
  "marks": [ { "at_ms": 421000, "label": null } ],  // si el sidecar los tiene (plan 07)
  "truncated": false
}
```

Campos ausentes por `payload_scope` **no se serializan** (no se manda `"text": null`
salvo que de verdad no haya transcript aún).

### 5.3 Eventos

```
webhook-status  { path: String, event: "recording_stopped"|"transcript_done",
                   attempt: u8, outcome: "sent"|"retrying"|"failed",
                   status_code: Option<u16>, error: Option<String> }
```

## 6. Migración / compatibilidad

- Grabaciones sin sidecar (legacy, o creadas antes de que el plan `02` exista): el
  payload usa `.txt` para `text`, `segments: []`, `channels: { mic: true, system: true }`
  por defecto (no hay forma de saber el mix real de una grabación vieja — se documenta
  así, no se inventa un valor con más precisión de la que existe).
- **Orden de implementación real**: si `05` se implementa antes que `02`,
  `metadata_and_segments` no tiene datos reales de `start`/`end`/`speaker` para mandar —
  se recomienda en ese caso ocultar la opción `metadata_and_segments` del `<select>` de
  contenido hasta que el sidecar exista (comprobación simple: ¿existe `<path>.json`?), y
  dejar solo `metadata_only` / `metadata_and_text` disponibles. No romper si el usuario ya
  la tenía guardada de una versión futura: degradar a `metadata_and_text` en silencio con
  un campo `"segments_unavailable": true`.
- `config.json` ausente o corrupto → `AppConfig::default()` (`enabled: false`). Nunca
  bloquea el arranque.
- `delete_recording`/`reveal_recording` no necesitan cambios: este plan no añade sidecars
  nuevos por grabación, solo un config global.

## 7. Plan de verificación

1. Arrancar la app con `config.json` inexistente → Setup muestra el toggle en "off", sin
   badge en topbar. Confirmar que no hay ningún log/tráfico de red (`lsof -i` o Wireshark
   si se quiere ser estricto) mientras se grava y transcribe con el webhook desactivado.
2. Activar el webhook con URL `http://localhost:5678/webhook-test/rekk` (n8n local) →
   guardar debe aceptar (host local). Pulsar "enviar prueba" → esperar `200` y ver el
   payload sintético llegar en n8n.
3. Cambiar la URL a `http://example.com` (no local, no HTTPS) → `save_webhook_config`
   debe devolver error y la UI no debe persistir el cambio.
4. Grabar algo corto, transcribir, confirmar que llega exactamente un POST (trigger
   `transcript_done` por defecto) con el `text` esperado.
5. Cambiar `trigger` a `both`, repetir → confirmar dos POSTs distintos con `event`
   distinto.
6. Apagar el servidor de destino, repetir una transcripción → confirmar 3 intentos
   (inmediato, ~5s, ~30s) vía logs/timestamps del receptor, y que la UI acaba mostrando
   `outcome: "failed"` sin bloquear ni la grabación ni la transcripción siguientes.
7. Verificar que "enviar prueba" nunca lee una grabación real (confirmar en el payload
   recibido que son datos sintéticos, no un transcript real).
8. Confirmar el badge de topbar aparece/desaparece exactamente al activar/desactivar,
   incluso con el drawer cerrado.
9. `resend_webhook` sobre una grabación antigua (con y sin `.json`) → confirmar payload
   coherente con §6.

## 8. Riesgos y estimación

- **Riesgo**: dependencia dura con el plan `02` para que `metadata_and_segments` tenga
  contenido real; si se implementa antes, hay que ocultar/degradar esa opción (§6) o
  aceptar mandar solo texto plano bajo un nombre de campo que promete más.
- **Riesgo**: la validación de "host local" para permitir HTTP (§3.4) es una heurística
  (rangos RFC1918 + `localhost`); un usuario con una VPN/tailscale que resuelve a una IP
  "pública" pero privada de facto quedará bloqueado a HTTPS — aceptable, es un límite de
  seguridad puesto a propósito, no un bug.
- **Riesgo**: sin cola persistente, un fallo de red durante el cierre de la app pierde la
  notificación (mitigado por `resend_webhook` manual, §3.5).
- **Estimación**: **M** (nuevo módulo de config compartido + hilo dedicado con
  reintentos + 3 comandos + UI nueva en Setup y Files). El módulo `config.rs` en
  particular es una inversión que el plan `07` reutiliza directamente, reduciendo su
  coste.
