# Plan 04 — Persistencia de configuración

> **Estado: implementado.** `src-tauri/src/config.rs` (nuevo), enganchado en `lib.rs`
> y `src/App.tsx`. 7 tests unitarios en `config.rs`. Pendiente la verificación manual
> de los pasos 2 y 7 de §7, que requieren interacción con la ventana.
>
> Desviación respecto al plan escrito: las secciones de otras features se conservan con
> `#[serde(flatten)]` sobre un `serde_json::Map`, en vez de con campos `Option<T>`
> declarados por adelantado. Preserva también secciones escritas por builds futuros, que
> los `Option<T>` habrían descartado en silencio.

> **Este plan no estaba en el encargo original.** Surgió al descubrir, verificándolo en
> código, que el proyecto no tiene *ningún* mecanismo de persistencia. Es prerequisito
> duro de los planes `05`, `06` y `07`, y arregla de paso un defecto actual.
>
> Consolida los diseños que los planes `05` (§3, `config.rs`) y `06` (§3.11) propusieron
> por separado. Ambos llegaron de forma independiente al mismo fichero, mismo módulo y
> misma forma; **este plan es el dueño y ellos lo consumen**.

## 1. Objetivo

Un único módulo de configuración persistente, con una sección por dominio, que sobreviva
al reinicio de la app y del que cuelguen las preferencias de whisper, webhook, resumen y
atajos sin que ninguna feature invente su propio mecanismo.

## 2. Estado actual

No existe persistencia de ningún tipo. Verificado:

- Sin `localStorage` / `sessionStorage` / `@tauri-apps/plugin-store` en `src/`.
- Los únicos `fs::write` / `create_dir_all` / `File::create` del backend son:
  directorio de grabaciones (`lib.rs:764`), directorio de modelos (`whisper.rs:133`),
  descarga del modelo (`whisper.rs:212`) y el `.txt` del transcript (`whisper.rs:401`).

**Defecto que esto causa hoy**: `activeModel` y `lang` son `useState` con valor por
defecto (`App.tsx:103`, `App.tsx:124`). El modelo y el idioma que elige el usuario **se
pierden en cada arranque**. Quien descargue el modelo `medium` y trabaje en inglés vuelve
a `small` + `es` cada vez que abre la app.

**Demanda entrante**: los planes `05` (webhook), `06` (proveedor de resumen) y `07`
(atajos) necesitan los tres persistir config.

## 3. Diseño

### 3.1 Ubicación

`dirs::data_dir()/io.dbr.rekk/config.json`
→ `~/Library/Application Support/io.dbr.rekk/config.json`, hermano de `models/`.

Va con los modelos y **no** con las grabaciones: `recording_dir()` (`lib.rs:759-766`)
resuelve a `~/Music/Rek/`, que es un directorio que el usuario navega y ordena. Un
`config.json` ahí es ruido y es borrable por accidente.

### 3.2 Forma: un fichero, una sección por dominio

```jsonc
// ~/Library/Application Support/io.dbr.rekk/config.json
{
  "version": 1,
  "whisper":  { "model": "small", "language": "es" },
  "webhook":  null,   // plan 05
  "summary":  null,   // plan 06
  "hotkeys":  null    // plan 07
}
```

Cada sección es `Option<T>` con `#[serde(default)]`, de modo que un `config.json` escrito
por una versión antigua se lee sin error en una nueva y viceversa: las claves
desconocidas se ignoran y las ausentes caen a `None`.

**Alternativa descartada — un fichero por feature** (`webhook.json`, `summary.json`…):
multiplica los puntos de fallo y el código de carga sin ganar nada; la escritura
concurrente de secciones distintas se resuelve igual de bien con el `Mutex` de 3.4.

**Alternativa descartada — `tauri-plugin-store`**: añade crate + paquete npm + entrada en
`capabilities/default.json` para lo que `serde_json` + `fs::rename` resuelven en ~50
líneas. Ambos agentes lo descartaron por separado con el mismo argumento, y es coherente
con el "sin base de datos, estado en el filesystem" que ya rige el proyecto.

### 3.3 Escritura atómica

`save_config` escribe a `config.json.part` y hace `fs::rename` sobre el destino. Es el
mismo patrón que ya usa la descarga de modelos (`whisper.rs:253`) y el que fija el plan
`02` para el sidecar. Sin esto, un cierre a mitad de escritura deja un JSON truncado que
la app no puede leer.

### 3.4 Estado en memoria y read-modify-write

`static CONFIG: Lazy<Mutex<AppConfig>>`, cargado una vez en `run()`, siguiendo la
convención de `RECORDER` / `MIC_ENABLED` (`lib.rs:42`).

Cada comando de guardado **sustituye solo su sección** y reescribe el fichero completo
bajo el `Mutex`. Guardar `webhook` nunca puede borrar `hotkeys`, ni al revés.

### 3.5 Nunca falla el arranque

`load_config()` devuelve `AppConfig::default()` si el fichero no existe, no parsea, o
tiene una `version` mayor que la soportada. No propaga error. Un `config.json` corrupto
degrada a valores por defecto; no deja la app sin arrancar.

Al degradar por corrupción, el fichero malo se renombra a `config.json.bak` antes de
sobrescribir, para no destruir en silencio una config que el usuario podría querer
recuperar a mano.

### 3.6 La API key del plan 06 — decisión pendiente de tu criterio

El plan `06` guarda la API key del proveedor compatible-OpenAI en este `config.json`.
En claro. Los ficheros creados por Rust heredan `0644` por defecto, es decir **legibles
por cualquier otro usuario de la máquina**.

Recomendación para v1, en orden de coste:

1. **`fs::set_permissions` a `0600`** en `save_config`. Una línea, elimina el problema del
   otro-usuario-en-la-máquina. Es el mínimo aceptable y lo que este plan asume.
2. **Keychain de macOS** (vía `security` CLI o crate `keyring`) solo para la key,
   dejando el resto en `config.json`. Es lo correcto, pero añade dependencia y un modo de
   fallo nuevo (prompt de Keychain).

Este plan implementa (1) y deja (2) como seguimiento. Si prefieres Keychain de entrada,
es el único punto de este plan que cambia.

## 4. Cambios por fichero

- **`src-tauri/src/config.rs`** *(nuevo, ~120 líneas)*: `AppConfig`, `WhisperSettings`,
  `config_path()`, `load_config()`, `save_config()`, `static CONFIG`.
  Las structs `WebhookConfig` / `SummarySettings` / `HotkeySettings` las definen sus
  planes; aquí solo se declaran los campos que las alojan.
- **`src-tauri/src/lib.rs`**: `mod config;`; llamada a `config::load_config()` al inicio
  de `run()` (`lib.rs:960-987`); comandos `get_config` y `set_whisper_settings`
  registrados en el `invoke_handler`.
- **`src/App.tsx`**: cargar la config en el `useEffect` de montaje junto a `setup_status`
  (`App.tsx:331`); inicializar `activeModel` y `lang` desde ella en vez de constantes;
  persistir al cambiarlos (`App.tsx:103`, `App.tsx:124`).

## 5. Contratos

```rust
#[tauri::command] fn get_config() -> AppConfig;                       // nunca falla
#[tauri::command] fn set_whisper_settings(model: String, language: String) -> Result<(), String>;
```

Los planes `05`, `06` y `07` añaden sus propios `get_*`/`set_*` por sección, todos
delegando en `config::save_config`.

## 6. Migración / compatibilidad

Sin migración: no hay nada que migrar. Primer arranque tras el cambio, no hay fichero →
`AppConfig::default()` → mismos valores que hoy (`small`, `es`). El usuario no nota
regresión, solo que a partir de ahí sus elecciones persisten.

`delete_recording` / `reveal_recording` no se tocan: esto es config global, no un sidecar
por grabación.

## 7. Plan de verificación

1. Arrancar sin `config.json` → app funciona, modelo `small`, idioma `es`. Confirmar que
   el fichero se crea al cambiar cualquiera de los dos.
2. Cambiar a modelo `medium` + idioma `en`, cerrar la app del todo, reabrir → deben
   persistir. **Este es el test que hoy falla.**
3. `chmod 000 config.json` → la app arranca con defaults, sin crash.
4. Escribir `{"version": 99}` → arranca con defaults y deja un `config.json.bak`.
5. Escribir JSON truncado a mano → arranca con defaults, deja `.bak`.
6. `ls -l config.json` → permisos `600`.
7. Con los planes 05/06/07 encima: guardar la sección de uno y comprobar que las secciones
   de los otros dos siguen intactas en disco.

## 8. Riesgos y estimación

**Estimación: S.** Es el plan más barato de los ocho y desbloquea tres de los otros.

Riesgos:

- **Bajo — orden de implementación.** Si `05`/`06`/`07` se empiezan antes que este, cada
  uno construirá su propia persistencia y habrá que deshacerlo. **Este plan va primero.**
- **Bajo — la key en claro.** Mitigado a `0600`; ver 3.6 si quieres Keychain.
- **Ninguno de compatibilidad**: no hay datos previos que romper.
