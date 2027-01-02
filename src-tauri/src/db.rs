//! Acceso transaccional a la base de datos SQLite local.
//!
//! `tauri-plugin-sql` usa un pool de conexiones: cada `execute`/`select` desde
//! JS puede tomar una conexión distinta, por lo que `BEGIN`/`COMMIT` repartidos
//! en varias llamadas no garantizan atomicidad. Las escrituras multi-sentencia
//! se ejecutan aquí sobre una única conexión `rusqlite` protegida por un
//! `Mutex`, usando `Connection::transaction()`.

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use rusqlite::backup::Backup;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager, State};

const SCHEMA_VERSION: i64 = 1;
static CONTADOR_TEMPORALES: AtomicU64 = AtomicU64::new(1);

pub struct DbState {
    pub conn: Mutex<Option<Connection>>,
    pub ruta: PathBuf,
}

impl DbState {
    fn bloquear(&self) -> Result<MutexGuard<'_, Option<Connection>>, String> {
        self.conn
            .lock()
            .map_err(|_| "DB_ERROR: No se pudo obtener la conexión a la base de datos.".to_string())
    }
}

/// Obtiene la conexión activa o devuelve un error claro si quedó cerrada.
fn conexion_abierta(slot: &mut Option<Connection>) -> Result<&mut Connection, String> {
    slot.as_mut().ok_or_else(|| {
        "DB_ERROR: La conexión a la base de datos está cerrada. Reinicia la aplicación."
            .to_string()
    })
}

fn abrir_conexion(db_path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(db_path)
        .map_err(|e| format!("DB_ERROR: No se pudo abrir '{}': {e}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("DB_ERROR: No se pudo configurar busy_timeout: {e}"))?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")
        .map_err(|e| format!("DB_ERROR: No se pudieron aplicar los PRAGMAs: {e}"))?;
    Ok(conn)
}

/// Campos de cada línea de venta que envía el frontend.
#[allow(dead_code)]
#[derive(serde::Deserialize)]
pub struct ItemVentaInput {
    pub producto_id: i64,
    pub cantidad: i64,
    #[serde(default)]
    pub precio_unitario: f64,
    #[serde(default)]
    pub subtotal: f64,
}

/// Datos de una venta nueva. `total`, precios y subtotales del frontend se
/// ignoran: se recalculan desde la base de datos dentro de la transacción.
#[allow(dead_code)]
#[derive(serde::Deserialize)]
pub struct VentaInput {
    #[serde(default)]
    pub total: f64,
    #[serde(default)]
    pub descuento: f64,
    #[serde(default)]
    pub cliente_id: Option<i64>,
    pub items: Vec<ItemVentaInput>,
}

/// Campos de cada línea al editar una venta existente.
#[allow(dead_code)]
#[derive(serde::Deserialize)]
pub struct ItemActualizarInput {
    #[serde(default)]
    pub id: i64,
    pub producto_id: i64,
    pub cantidad_nueva: i64,
    /// Se conserva en el contrato con el frontend, pero se ignora: la cantidad
    /// anterior autoritativa se lee de `venta_detalles` dentro de la transacción.
    #[serde(default)]
    pub cantidad_anterior: i64,
    /// Se conserva en el contrato con el frontend, pero se ignora: el precio
    /// autoritativo se lee de `productos`.
    #[serde(default)]
    pub precio_unitario: f64,
}

/// Datos para actualizar cliente, descuento y líneas de una venta.
#[derive(serde::Deserialize)]
pub struct VentaActualizarInput {
    pub venta_id: i64,
    #[serde(default)]
    pub cliente_id: Option<i64>,
    #[serde(default)]
    pub descuento: f64,
    pub items: Vec<ItemActualizarInput>,
}

#[derive(serde::Deserialize)]
pub struct ProductoInput {
    pub codigo_barras: String,
    pub nombre: String,
    #[serde(default)]
    pub nombre_etiqueta: Option<String>,
    #[serde(default)]
    pub categoria: Option<String>,
    pub precio_compra: f64,
    pub precio_venta: f64,
    #[serde(default)]
    pub stock: i64,
    #[serde(default)]
    pub stock_minimo: i64,
}

#[derive(serde::Deserialize)]
pub struct ClienteInput {
    pub nombre: String,
    #[serde(default)]
    pub documento: Option<String>,
    #[serde(default)]
    pub telefono: Option<String>,
    #[serde(default)]
    pub correo: Option<String>,
    #[serde(default)]
    pub direccion: Option<String>,
    #[serde(default)]
    pub notas: Option<String>,
    #[serde(default)]
    pub datos_extra: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct FilaImportacionInput {
    pub clave: String,
    #[serde(default)]
    pub producto_id: Option<i64>,
    pub nombre: String,
    #[serde(default)]
    pub nombre_etiqueta: Option<String>,
    #[serde(default)]
    pub codigo_barras: Option<String>,
    #[serde(default)]
    pub categoria: Option<String>,
    #[serde(default)]
    pub precio_compra: Option<f64>,
    #[serde(default)]
    pub precio_venta: Option<f64>,
    #[serde(default)]
    pub cantidad: Option<i64>,
}

#[derive(serde::Serialize)]
pub struct RespaldoInfo {
    nombre: String,
    ruta: String,
    fecha: u64,
    tamano_bytes: u64,
}

fn db_error(err: impl std::fmt::Display) -> String {
    format!("DB_ERROR: {err}")
}

// ============================================================
//  Migraciones versionadas (PRAGMA user_version)
// ============================================================

const ESQUEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS productos (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  codigo_barras TEXT UNIQUE NOT NULL,
  nombre TEXT NOT NULL,
  nombre_etiqueta TEXT,
  categoria TEXT,
  precio_compra REAL NOT NULL,
  precio_venta REAL NOT NULL,
  stock INTEGER NOT NULL DEFAULT 0,
  stock_minimo INTEGER NOT NULL DEFAULT 5
);
CREATE TABLE IF NOT EXISTS clientes (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  nombre TEXT NOT NULL,
  documento TEXT UNIQUE,
  telefono TEXT,
  correo TEXT,
  direccion TEXT,
  notas TEXT,
  tipo TEXT DEFAULT 'normal',
  datos_extra TEXT DEFAULT '{}',
  fundacion_id INTEGER,
  codigo_miembro TEXT
);
CREATE TABLE IF NOT EXISTS ventas (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  fecha DATETIME DEFAULT CURRENT_TIMESTAMP,
  total REAL NOT NULL,
  descuento REAL DEFAULT 0,
  cliente_id INTEGER,
  estado TEXT DEFAULT 'vigente',
  fecha_anulacion TEXT,
  motivo_anulacion TEXT,
  usuario_anulacion TEXT,
  FOREIGN KEY (cliente_id) REFERENCES clientes(id)
);
CREATE TABLE IF NOT EXISTS venta_detalles (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  venta_id INTEGER NOT NULL,
  producto_id INTEGER NOT NULL,
  cantidad INTEGER NOT NULL,
  precio_unitario REAL NOT NULL,
  subtotal REAL NOT NULL,
  FOREIGN KEY (venta_id) REFERENCES ventas(id),
  FOREIGN KEY (producto_id) REFERENCES productos(id)
);
CREATE TABLE IF NOT EXISTS fundaciones (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  nombre TEXT NOT NULL UNIQUE,
  documento TEXT,
  telefono TEXT,
  correo TEXT,
  direccion TEXT,
  notas TEXT,
  datos_extra TEXT DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS movimientos_inventario (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  producto_id INTEGER NOT NULL,
  tipo TEXT NOT NULL,
  cantidad INTEGER NOT NULL,
  motivo TEXT,
  fecha DATETIME DEFAULT (datetime('now', 'localtime')),
  usuario TEXT DEFAULT 'Admin',
  FOREIGN KEY (producto_id) REFERENCES productos(id)
);
CREATE TABLE IF NOT EXISTS importaciones_factura (
  clave TEXT PRIMARY KEY,
  estado TEXT NOT NULL,
  producto_id INTEGER,
  nombre TEXT NOT NULL,
  cantidad INTEGER NOT NULL,
  fecha DATETIME DEFAULT (datetime('now', 'localtime'))
);
"#;

fn columna_existe(tx: &Transaction<'_>, tabla: &str, columna: &str) -> Result<bool, String> {
    let mut stmt = tx
        .prepare(&format!("PRAGMA table_info({tabla})"))
        .map_err(db_error)?;
    let nombres = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    Ok(nombres
        .iter()
        .any(|nombre| nombre.eq_ignore_ascii_case(columna)))
}

fn agregar_columna_si_falta(
    tx: &Transaction<'_>,
    tabla: &str,
    columna: &str,
    definicion: &str,
) -> Result<(), String> {
    if columna_existe(tx, tabla, columna)? {
        return Ok(());
    }
    tx.execute(
        &format!("ALTER TABLE {tabla} ADD COLUMN {columna} {definicion}"),
        [],
    )
    .map_err(db_error)?;
    Ok(())
}

/// Aplica migraciones de esquema de forma idempotente y atómica.
/// v1: esquema base + columnas heredadas + auditoría de anulación de ventas.
fn migrar(conn: &mut Connection) -> Result<(), String> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(db_error)?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }

    let tx = conn.transaction().map_err(db_error)?;
    tx.execute_batch(ESQUEMA_V1).map_err(db_error)?;

    // Columnas agregadas históricamente a instalaciones existentes.
    agregar_columna_si_falta(&tx, "productos", "nombre_etiqueta", "TEXT")?;
    agregar_columna_si_falta(&tx, "clientes", "tipo", "TEXT DEFAULT 'normal'")?;
    agregar_columna_si_falta(&tx, "clientes", "datos_extra", "TEXT DEFAULT '{}'")?;
    agregar_columna_si_falta(&tx, "clientes", "fundacion_id", "INTEGER")?;
    agregar_columna_si_falta(&tx, "clientes", "codigo_miembro", "TEXT")?;
    agregar_columna_si_falta(&tx, "fundaciones", "datos_extra", "TEXT DEFAULT '{}'")?;
    agregar_columna_si_falta(
        &tx,
        "movimientos_inventario",
        "usuario",
        "TEXT DEFAULT 'Admin'",
    )?;

    // Auditoría de anulación de ventas (sin borrar cabecera ni detalles).
    agregar_columna_si_falta(&tx, "ventas", "estado", "TEXT DEFAULT 'vigente'")?;
    agregar_columna_si_falta(&tx, "ventas", "fecha_anulacion", "TEXT")?;
    agregar_columna_si_falta(&tx, "ventas", "motivo_anulacion", "TEXT")?;
    agregar_columna_si_falta(&tx, "ventas", "usuario_anulacion", "TEXT")?;
    tx.execute(
        "UPDATE ventas SET estado = 'vigente' WHERE estado IS NULL OR TRIM(estado) = ''",
        [],
    )
    .map_err(db_error)?;

    tx.execute(&format!("PRAGMA user_version = {SCHEMA_VERSION}"), [])
        .map_err(db_error)?;
    tx.commit().map_err(db_error)?;
    Ok(())
}

/// Abre la misma base de datos que `tauri-plugin-sql` (`sqlite:inventario.db`).
///
/// El plugin resuelve el archivo como `app_config_dir()/inventario.db`. En
/// Windows `app_config_dir()` y `app_data_dir()` coinciden
/// (`%APPDATA%\com.christian-menco.magaji`), pero en Linux/macOS difieren, así
/// que usamos `app_config_dir()` para apuntar siempre al mismo archivo.
pub fn init(app: &AppHandle) -> Result<DbState, String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("DB_ERROR: No se pudo resolver app_config_dir: {e}"))?;
    fs::create_dir_all(&dir).map_err(|e| {
        format!(
            "DB_ERROR: No se pudo crear el directorio de datos '{}': {e}",
            dir.display()
        )
    })?;

    let db_path = dir.join("inventario.db");
    let mut conn = abrir_conexion(&db_path)?;
    migrar(&mut conn)?;

    Ok(DbState {
        conn: Mutex::new(Some(conn)),
        ruta: db_path,
    })
}

// ============================================================
//  Helpers monetarios y de productos/stock
// ============================================================

fn monto2(valor: f64) -> f64 {
    (valor * 100.0).round() / 100.0
}

fn validar_cliente(tx: &Transaction<'_>, cliente_id: Option<i64>) -> Result<(), String> {
    if let Some(id) = cliente_id {
        let existe: Option<i64> = tx
            .query_row("SELECT id FROM clientes WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(db_error)?;
        if existe.is_none() {
            return Err(format!(
                "CLIENTE_NO_EXISTE: El cliente seleccionado (ID {id}) ya no existe."
            ));
        }
    }
    Ok(())
}

struct ProductoDb {
    stock: i64,
    nombre: String,
    precio_venta: f64,
}

fn obtener_producto(tx: &Transaction<'_>, id: i64) -> Result<Option<ProductoDb>, String> {
    tx.query_row(
        "SELECT stock, nombre, precio_venta FROM productos WHERE id = ?1",
        [id],
        |row| {
            Ok(ProductoDb {
                stock: row.get(0)?,
                nombre: row.get(1)?,
                precio_venta: row.get(2)?,
            })
        },
    )
    .optional()
    .map_err(db_error)
}

fn registrar_movimiento_tx(
    tx: &Transaction<'_>,
    producto_id: i64,
    tipo: &str,
    cantidad: i64,
    motivo: &str,
) -> Result<(), String> {
    tx.execute(
        "INSERT INTO movimientos_inventario (producto_id, tipo, cantidad, motivo) VALUES (?1, ?2, ?3, ?4)",
        params![producto_id, tipo, cantidad, motivo],
    )
    .map_err(db_error)?;
    Ok(())
}

fn devolver_stock(tx: &Transaction<'_>, producto_id: i64, cantidad: i64, contexto: &str) -> Result<(), String> {
    let afectadas = tx
        .execute(
            "UPDATE productos SET stock = stock + ?1 WHERE id = ?2",
            params![cantidad, producto_id],
        )
        .map_err(db_error)?;
    if afectadas != 1 {
        return Err(format!(
            "PRODUCTO_NO_EXISTE: {contexto} (ID {producto_id}) ya no existe en el catálogo."
        ));
    }
    Ok(())
}

fn descontar_stock(
    tx: &Transaction<'_>,
    producto_id: i64,
    cantidad: i64,
    faltante_mensaje: &str,
) -> Result<(), String> {
    let afectadas = tx
        .execute(
            "UPDATE productos SET stock = stock - ?1 WHERE id = ?2 AND stock >= ?1",
            params![cantidad, producto_id],
        )
        .map_err(db_error)?;
    if afectadas == 1 {
        return Ok(());
    }
    match obtener_producto(tx, producto_id)? {
        Some(producto) => Err(format!(
            "STOCK_INSUFICIENTE: Stock insuficiente de \"{}\": disponibles {}, {faltante_mensaje}.",
            producto.nombre, producto.stock
        )),
        None => Err(format!(
            "PRODUCTO_NO_EXISTE: Un producto de la operación (ID {producto_id}) ya no existe en el catálogo."
        )),
    }
}

fn normalizar_descuento(descuento: f64, subtotal: f64) -> Result<f64, String> {
    if !descuento.is_finite() || descuento < 0.0 {
        return Err(
            "DESCUENTO_INVALIDO: El descuento debe ser un número mayor o igual a 0.".to_string(),
        );
    }
    let descuento = monto2(descuento);
    if descuento > subtotal + 0.0001 {
        return Err(format!(
            "DESCUENTO_INVALIDO: El descuento (${:.2}) no puede superar el subtotal (${:.2}).",
            descuento, subtotal
        ));
    }
    Ok(descuento)
}

// ============================================================
//  Ventas transaccionales
// ============================================================

fn registrar_venta_tx(tx: &Transaction<'_>, venta: &VentaInput) -> Result<i64, String> {
    if venta.items.is_empty() {
        return Err("CARRITO_VACIO: No hay productos en el carrito.".to_string());
    }
    validar_cliente(tx, venta.cliente_id)?;

    // Un mismo producto puede venir en varias líneas: agrupamos para validar stock.
    let mut requerido: BTreeMap<i64, i64> = BTreeMap::new();
    let mut productos: HashMap<i64, ProductoDb> = HashMap::new();
    for item in &venta.items {
        if item.producto_id <= 0 || item.cantidad <= 0 {
            return Err("ITEM_INVALIDO: Hay un producto con cantidad inválida en el carrito.".to_string());
        }
        *requerido.entry(item.producto_id).or_insert(0) += item.cantidad;
    }

    for (producto_id, cantidad) in &requerido {
        match obtener_producto(tx, *producto_id)? {
            None => {
                return Err(format!(
                    "PRODUCTO_NO_EXISTE: Un producto del carrito (ID {producto_id}) ya no existe en el catálogo."
                ));
            }
            Some(producto) => {
                if producto.stock < *cantidad {
                    return Err(format!(
                        "STOCK_INSUFICIENTE: Stock insuficiente de \"{}\": disponibles {}, se intentan vender {cantidad}.",
                        producto.nombre, producto.stock
                    ));
                }
                productos.insert(*producto_id, producto);
            }
        }
    }

    // Precio autoritativo desde la base de datos; se ignora el precio/subtotal del frontend.
    let mut lineas: Vec<(&ItemVentaInput, f64, f64)> = Vec::with_capacity(venta.items.len());
    let mut subtotal = 0.0;
    for item in &venta.items {
        let producto = productos
            .get(&item.producto_id)
            .ok_or_else(|| format!("PRODUCTO_NO_EXISTE: Producto ID {} no disponible.", item.producto_id))?;
        let precio = monto2(producto.precio_venta);
        let subtotal_linea = monto2(precio * item.cantidad as f64);
        subtotal = monto2(subtotal + subtotal_linea);
        lineas.push((item, precio, subtotal_linea));
    }

    let descuento = normalizar_descuento(venta.descuento, subtotal)?;
    let total = monto2(subtotal - descuento);
    if !total.is_finite() || total < 0.0 {
        return Err("TOTAL_INVALIDO: El total de la venta no es válido.".to_string());
    }

    tx.execute(
        "INSERT INTO ventas (total, descuento, cliente_id, fecha, estado) VALUES (?1, ?2, ?3, datetime('now', 'localtime'), 'vigente')",
        params![total, descuento, venta.cliente_id],
    )
    .map_err(db_error)?;
    let venta_id = tx.last_insert_rowid();

    for (item, precio, subtotal_linea) in lineas {
        tx.execute(
            "INSERT INTO venta_detalles (venta_id, producto_id, cantidad, precio_unitario, subtotal) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                venta_id,
                item.producto_id,
                item.cantidad,
                precio,
                subtotal_linea
            ],
        )
        .map_err(db_error)?;

        let afectadas = tx
            .execute(
                "UPDATE productos SET stock = stock - ?1 WHERE id = ?2 AND stock >= ?1",
                params![item.cantidad, item.producto_id],
            )
            .map_err(db_error)?;
        if afectadas != 1 {
            return match obtener_producto(tx, item.producto_id)? {
                Some(producto) => Err(format!(
                    "STOCK_INSUFICIENTE: Stock insuficiente de \"{}\": disponibles {}, se intentan vender {}.",
                    producto.nombre, producto.stock, item.cantidad
                )),
                None => Err(format!(
                    "PRODUCTO_NO_EXISTE: Un producto del carrito (ID {}) ya no existe en el catálogo.",
                    item.producto_id
                )),
            };
        }

        registrar_movimiento_tx(
            tx,
            item.producto_id,
            "salida",
            item.cantidad,
            &format!("Venta #{venta_id}"),
        )?;
    }

    Ok(venta_id)
}

/// Registra cabecera, detalles, descuento de stock y movimientos de una venta
/// dentro de una única transacción SQLite.
#[tauri::command]
pub fn registrar_venta(venta: VentaInput, state: State<'_, DbState>) -> Result<i64, String> {
    let mut slot = state.bloquear()?;
    let conn = conexion_abierta(&mut slot)?;
    let tx = conn.transaction().map_err(db_error)?;
    let venta_id = registrar_venta_tx(&tx, &venta)?;
    tx.commit().map_err(db_error)?;
    Ok(venta_id)
}

fn anular_venta_tx(
    tx: &Transaction<'_>,
    venta_id: i64,
    motivo: Option<&str>,
    usuario: Option<&str>,
) -> Result<(), String> {
    let estado: Option<String> = tx
        .query_row(
            "SELECT COALESCE(estado, 'vigente') FROM ventas WHERE id = ?1",
            [venta_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    match estado.as_deref() {
        None => return Err("VENTA_NO_EXISTE: La venta indicada no existe.".to_string()),
        Some("anulada") => {
            return Err("VENTA_YA_ANULADA: La venta ya fue anulada anteriormente.".to_string());
        }
        Some(_) => {}
    }

    let detalles: Vec<(i64, i64)> = {
        let mut stmt = tx
            .prepare("SELECT producto_id, cantidad FROM venta_detalles WHERE venta_id = ?1")
            .map_err(db_error)?;
        let filas = stmt
            .query_map([venta_id], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
            .map_err(db_error)?;
        filas.collect::<Result<Vec<_>, _>>().map_err(db_error)?
    };

    let motivo_limpio = motivo.map(str::trim).filter(|m| !m.is_empty()).unwrap_or("No especificado");
    let usuario_limpio = usuario.map(str::trim).filter(|u| !u.is_empty()).unwrap_or("Admin");

    for (producto_id, cantidad) in detalles {
        devolver_stock(tx, producto_id, cantidad, "Un producto de la venta")?;
        registrar_movimiento_tx(
            tx,
            producto_id,
            "entrada",
            cantidad,
            &format!("Anulación venta #{venta_id} — {motivo_limpio}"),
        )?;
    }

    let afectadas = tx
        .execute(
            "UPDATE ventas
             SET estado = 'anulada',
                 fecha_anulacion = datetime('now', 'localtime'),
                 motivo_anulacion = ?1,
                 usuario_anulacion = ?2
             WHERE id = ?3 AND COALESCE(estado, 'vigente') != 'anulada'",
            params![motivo_limpio, usuario_limpio, venta_id],
        )
        .map_err(db_error)?;
    if afectadas != 1 {
        return Err("VENTA_YA_ANULADA: La venta ya fue anulada anteriormente.".to_string());
    }
    Ok(())
}

/// Anula una venta: restaura stock, registra movimientos y marca la venta como
/// anulada conservando cabecera y detalles para auditoría.
#[tauri::command]
pub fn anular_venta(
    venta_id: i64,
    motivo: Option<String>,
    usuario: Option<String>,
    state: State<'_, DbState>,
) -> Result<(), String> {
    let mut slot = state.bloquear()?;
    let conn = conexion_abierta(&mut slot)?;
    let tx = conn.transaction().map_err(db_error)?;
    anular_venta_tx(&tx, venta_id, motivo.as_deref(), usuario.as_deref())?;
    tx.commit().map_err(db_error)?;
    Ok(())
}

fn actualizar_venta_tx(tx: &Transaction<'_>, venta: &VentaActualizarInput) -> Result<(), String> {
    if !venta.descuento.is_finite() || venta.descuento < 0.0 {
        return Err(
            "DESCUENTO_INVALIDO: El descuento debe ser un número mayor o igual a 0.".to_string(),
        );
    }
    if venta.items.is_empty() {
        return Err("VENTA_SIN_DETALLES: La venta debe conservar al menos un producto; usa Anular venta.".to_string());
    }
    validar_cliente(tx, venta.cliente_id)?;

    let estado: Option<String> = tx
        .query_row(
            "SELECT COALESCE(estado, 'vigente') FROM ventas WHERE id = ?1",
            [venta.venta_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    match estado.as_deref() {
        None => return Err("VENTA_NO_EXISTE: La venta indicada no existe.".to_string()),
        Some("anulada") => {
            return Err("VENTA_ANULADA: No se puede editar una venta anulada.".to_string());
        }
        Some(_) => {}
    }

    // Estado autoritativo actual de las líneas de ESTA venta.
    let mut existentes: HashMap<i64, (i64, i64)> = HashMap::new();
    {
        let mut stmt = tx
            .prepare("SELECT id, producto_id, cantidad FROM venta_detalles WHERE venta_id = ?1")
            .map_err(db_error)?;
        let filas = stmt
            .query_map([venta.venta_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))
            })
            .map_err(db_error)?;
        for fila in filas {
            let (id, producto_id, cantidad) = fila.map_err(db_error)?;
            existentes.insert(id, (producto_id, cantidad));
        }
    }

    let mut vistos: HashSet<i64> = HashSet::new();
    let mut nuevos: Vec<&ItemActualizarInput> = Vec::new();
    let mut actualizaciones: Vec<(i64, &ItemActualizarInput, i64, i64)> = Vec::new(); // id, item, prod_actual, cant_actual

    for item in &venta.items {
        if item.producto_id <= 0 || item.cantidad_nueva < 0 {
            return Err("ITEM_INVALIDO: Hay un producto con cantidad inválida en la venta.".to_string());
        }
        if item.id > 0 {
            if !vistos.insert(item.id) {
                return Err(format!(
                    "DETALLE_DUPLICADO: La línea ID {} está repetida en la edición.",
                    item.id
                ));
            }
            let Some(&(producto_actual, cantidad_actual)) = existentes.get(&item.id) else {
                return Err(format!(
                    "DETALLE_NO_PERTENECE: La línea ID {} no pertenece a esta venta o ya no existe.",
                    item.id
                ));
            };
            if producto_actual != item.producto_id {
                return Err(format!(
                    "DETALLE_INVALIDO: No se puede cambiar el producto de la línea ID {}.",
                    item.id
                ));
            }
            actualizaciones.push((item.id, item, producto_actual, cantidad_actual));
        } else if item.cantidad_nueva > 0 {
            nuevos.push(item);
        }
    }

    // Si otra edición eliminó una línea que esta edición no conoce, rechazamos
    // para no sobrescribir silenciosamente un estado más reciente.
    if let Some(id_faltante) = existentes
        .keys()
        .find(|id| !vistos.contains(id))
        .copied()
    {
        return Err(format!(
            "VENTA_DESACTUALIZADA: La venta cambió desde que se abrió la edición (línea ID {id_faltante}). Recarga la venta e inténtalo de nuevo."
        ));
    }

    let mut productos: HashMap<i64, ProductoDb> = HashMap::new();
    let mut delta_stock: BTreeMap<i64, i64> = BTreeMap::new(); // positivo = devolver stock

    let cargar_producto = |producto_id: i64,
                               cache: &mut HashMap<i64, ProductoDb>|
     -> Result<(), String> {
        if !cache.contains_key(&producto_id) {
            match obtener_producto(tx, producto_id)? {
                Some(p) => {
                    cache.insert(producto_id, p);
                }
                None => {
                    return Err(format!(
                        "PRODUCTO_NO_EXISTE: Un producto de la venta (ID {producto_id}) ya no existe en el catálogo."
                    ));
                }
            }
        }
        Ok(())
    };

    // Validar productos/precios y calcular deltas netos de stock por producto.
    for (_, item, producto_id, cantidad_actual) in &actualizaciones {
        // Aunque se elimine la línea, el producto debe existir para devolver stock.
        cargar_producto(*producto_id, &mut productos)?;
        *delta_stock.entry(*producto_id).or_insert(0) += *cantidad_actual - item.cantidad_nueva;
    }
    for item in &nuevos {
        cargar_producto(item.producto_id, &mut productos)?;
        *delta_stock.entry(item.producto_id).or_insert(0) -= item.cantidad_nueva;
    }

    // Pre-validar stock disponible para cada producto con consumo neto.
    for (producto_id, delta) in &delta_stock {
        if *delta < 0 {
            let faltante = -*delta;
            let producto = productos
                .get(producto_id)
                .ok_or_else(|| format!("PRODUCTO_NO_EXISTE: Producto ID {producto_id} no disponible."))?;
            if producto.stock < faltante {
                return Err(format!(
                    "STOCK_INSUFICIENTE: Stock insuficiente de \"{}\": disponibles {}, faltan {faltante} para el aumento.",
                    producto.nombre, producto.stock
                ));
            }
        }
    }

    // Aplicar cambios de líneas y movimientos.
    for (id, item, producto_id, cantidad_actual) in &actualizaciones {
        if item.cantidad_nueva == 0 {
            let afectadas = tx
                .execute(
                    "DELETE FROM venta_detalles WHERE id = ?1 AND venta_id = ?2",
                    params![id, venta.venta_id],
                )
                .map_err(db_error)?;
            if afectadas != 1 {
                return Err("VENTA_DESACTUALIZADA: La línea cambió durante la edición. Recarga la venta.".to_string());
            }
            registrar_movimiento_tx(
                tx,
                *producto_id,
                "entrada",
                *cantidad_actual,
                &format!("Edición venta #{} — item eliminado", venta.venta_id),
            )?;
        } else {
            let producto = productos
                .get(producto_id)
                .ok_or_else(|| format!("PRODUCTO_NO_EXISTE: Producto ID {producto_id} no disponible."))?;
            let precio = monto2(producto.precio_venta);
            let subtotal_linea = monto2(precio * item.cantidad_nueva as f64);
            let afectadas = tx
                .execute(
                    "UPDATE venta_detalles SET cantidad = ?1, precio_unitario = ?2, subtotal = ?3 WHERE id = ?4 AND venta_id = ?5",
                    params![item.cantidad_nueva, precio, subtotal_linea, id, venta.venta_id],
                )
                .map_err(db_error)?;
            if afectadas != 1 {
                return Err("VENTA_DESACTUALIZADA: La línea cambió durante la edición. Recarga la venta.".to_string());
            }
            let diff = *cantidad_actual - item.cantidad_nueva;
            if diff > 0 {
                registrar_movimiento_tx(
                    tx,
                    *producto_id,
                    "entrada",
                    diff,
                    &format!("Edición venta #{}", venta.venta_id),
                )?;
            } else if diff < 0 {
                registrar_movimiento_tx(
                    tx,
                    *producto_id,
                    "salida",
                    -diff,
                    &format!("Edición venta #{}", venta.venta_id),
                )?;
            }
        }
    }

    for item in &nuevos {
        let producto = productos
            .get(&item.producto_id)
            .ok_or_else(|| format!("PRODUCTO_NO_EXISTE: Producto ID {} no disponible.", item.producto_id))?;
        let precio = monto2(producto.precio_venta);
        let subtotal_linea = monto2(precio * item.cantidad_nueva as f64);
        tx.execute(
            "INSERT INTO venta_detalles (venta_id, producto_id, cantidad, precio_unitario, subtotal) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                venta.venta_id,
                item.producto_id,
                item.cantidad_nueva,
                precio,
                subtotal_linea
            ],
        )
        .map_err(db_error)?;
        registrar_movimiento_tx(
            tx,
            item.producto_id,
            "salida",
            item.cantidad_nueva,
            &format!("Edición venta #{} — producto agregado", venta.venta_id),
        )?;
    }

    // Aplicar stock una sola vez por producto usando el delta neto (evita
    // falsos negativos cuando la misma venta reduce y aumenta el mismo producto).
    for (producto_id, delta) in &delta_stock {
        if *delta > 0 {
            devolver_stock(tx, *producto_id, *delta, "Un producto de la venta")?;
        } else if *delta < 0 {
            let cantidad = -*delta;
            descontar_stock(
                tx,
                *producto_id,
                cantidad,
                &format!("faltan {cantidad} para el aumento"),
            )?;
        }
    }

    let (cantidad_lineas, subtotal): (i64, f64) = tx
        .query_row(
            "SELECT COUNT(*), CAST(COALESCE(SUM(subtotal), 0) AS REAL) FROM venta_detalles WHERE venta_id = ?1",
            [venta.venta_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(db_error)?;
    if cantidad_lineas == 0 {
        return Err("VENTA_SIN_DETALLES: La venta debe conservar al menos un producto; usa Anular venta.".to_string());
    }
    let subtotal = monto2(subtotal);
    let descuento = normalizar_descuento(venta.descuento, subtotal)?;
    let total = monto2(subtotal - descuento);

    let afectadas = tx
        .execute(
            "UPDATE ventas SET cliente_id = ?1, descuento = ?2, total = ?3 WHERE id = ?4",
            params![venta.cliente_id, descuento, total, venta.venta_id],
        )
        .map_err(db_error)?;
    if afectadas != 1 {
        return Err("VENTA_NO_EXISTE: La venta indicada no existe.".to_string());
    }
    Ok(())
}

/// Actualiza cliente, descuento y líneas de una venta, ajustando stock y
/// registrando movimientos en una única transacción.
#[tauri::command]
pub fn actualizar_venta(
    venta: VentaActualizarInput,
    state: State<'_, DbState>,
) -> Result<(), String> {
    let mut slot = state.bloquear()?;
    let conn = conexion_abierta(&mut slot)?;
    let tx = conn.transaction().map_err(db_error)?;
    actualizar_venta_tx(&tx, &venta)?;
    tx.commit().map_err(db_error)?;
    Ok(())
}

// ============================================================
//  Productos, movimientos y clientes transaccionales
// ============================================================

fn validar_producto(p: &ProductoInput) -> Result<(), String> {
    if p.nombre.trim().is_empty() {
        return Err("NOMBRE_REQUERIDO: El nombre del producto es obligatorio.".to_string());
    }
    if p.codigo_barras.trim().is_empty() {
        return Err("CODIGO_INVALIDO: El código de barras es obligatorio.".to_string());
    }
    if !p.precio_venta.is_finite() || p.precio_venta <= 0.0 {
        return Err("PRECIO_VENTA_INVALIDO: El precio de venta debe ser mayor a 0.".to_string());
    }
    if !p.precio_compra.is_finite() || p.precio_compra < 0.0 {
        return Err("PRECIO_COMPRA_INVALIDO: El precio de compra no puede ser negativo.".to_string());
    }
    if p.stock < 0 || p.stock_minimo < 0 {
        return Err("STOCK_INVALIDO: El stock no puede ser negativo.".to_string());
    }
    Ok(())
}

/// Inserta producto y movimiento de stock inicial en una única transacción.
///
/// Contrato: `codigo_barras` debe venir no vacío; el frontend lo valida/genera
/// con `sanearProducto`. En cambio, `importar_fila_factura` genera un RCN en
/// Rust cuando el código falta.
#[tauri::command]
pub fn crear_producto(producto: ProductoInput, state: State<'_, DbState>) -> Result<i64, String> {
    validar_producto(&producto)?;
    let mut slot = state.bloquear()?;
    let conn = conexion_abierta(&mut slot)?;
    let tx = conn.transaction().map_err(db_error)?;
    tx.execute(
        "INSERT INTO productos (codigo_barras, nombre, nombre_etiqueta, categoria, precio_compra, precio_venta, stock, stock_minimo)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            producto.codigo_barras.trim(),
            producto.nombre.trim(),
            producto.nombre_etiqueta.unwrap_or_default(),
            producto
                .categoria
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| "Sin Categoría".to_string()),
            monto2(producto.precio_compra),
            monto2(producto.precio_venta),
            producto.stock,
            producto.stock_minimo
        ],
    )
    .map_err(db_error)?;
    let id = tx.last_insert_rowid();
    if producto.stock > 0 {
        registrar_movimiento_tx(
            &tx,
            id,
            "entrada",
            producto.stock,
            "Stock inicial del producto",
        )?;
    }
    tx.commit().map_err(db_error)?;
    Ok(id)
}

/// Actualiza producto y movimiento de ajuste de stock en una única transacción.
#[tauri::command]
pub fn actualizar_producto(
    id: i64,
    producto: ProductoInput,
    state: State<'_, DbState>,
) -> Result<(), String> {
    validar_producto(&producto)?;
    let mut slot = state.bloquear()?;
    let conn = conexion_abierta(&mut slot)?;
    let tx = conn.transaction().map_err(db_error)?;

    let stock_anterior: Option<i64> = tx
        .query_row("SELECT stock FROM productos WHERE id = ?1", [id], |row| row.get(0))
        .optional()
        .map_err(db_error)?;
    let Some(stock_anterior) = stock_anterior else {
        return Err("PRODUCTO_NO_EXISTE: El producto que intenta editar ya no existe.".to_string());
    };

    let afectadas = tx
        .execute(
            "UPDATE productos
             SET codigo_barras = ?1, nombre = ?2, nombre_etiqueta = ?3, categoria = ?4,
                 precio_compra = ?5, precio_venta = ?6, stock = ?7, stock_minimo = ?8
             WHERE id = ?9",
            params![
                producto.codigo_barras.trim(),
                producto.nombre.trim(),
                producto.nombre_etiqueta.unwrap_or_default(),
                producto
                    .categoria
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty())
                    .unwrap_or_else(|| "Sin Categoría".to_string()),
                monto2(producto.precio_compra),
                monto2(producto.precio_venta),
                producto.stock,
                producto.stock_minimo,
                id
            ],
        )
        .map_err(db_error)?;
    if afectadas != 1 {
        return Err("PRODUCTO_NO_EXISTE: El producto que intenta editar ya no existe.".to_string());
    }

    let diferencia = producto.stock - stock_anterior;
    if diferencia != 0 {
        registrar_movimiento_tx(
            &tx,
            id,
            if diferencia > 0 { "entrada" } else { "salida" },
            diferencia.abs(),
            "Ajuste manual desde Productos",
        )?;
    }
    tx.commit().map_err(db_error)?;
    Ok(())
}

/// Elimina producto y movimientos asociados si no tiene ventas registradas.
#[tauri::command]
pub fn eliminar_producto(id: i64, state: State<'_, DbState>) -> Result<(), String> {
    let mut slot = state.bloquear()?;
    let conn = conexion_abierta(&mut slot)?;
    let tx = conn.transaction().map_err(db_error)?;
    let ventas: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM venta_detalles WHERE producto_id = ?1",
            [id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if ventas > 0 {
        return Err("TIENE_VENTAS: No se puede eliminar: el producto tiene ventas registradas.".to_string());
    }
    tx.execute("DELETE FROM movimientos_inventario WHERE producto_id = ?1", [id])
        .map_err(db_error)?;
    let afectadas = tx
        .execute("DELETE FROM productos WHERE id = ?1", [id])
        .map_err(db_error)?;
    if afectadas != 1 {
        return Err("PRODUCTO_NO_EXISTE: El producto ya no existe.".to_string());
    }
    tx.commit().map_err(db_error)?;
    Ok(())
}

/// Registra un movimiento manual de inventario y actualiza el stock atómicamente.
#[tauri::command]
pub fn registrar_movimiento(
    producto_id: i64,
    tipo: String,
    cantidad: i64,
    motivo: String,
    state: State<'_, DbState>,
) -> Result<(), String> {
    if tipo != "entrada" && tipo != "salida" {
        return Err("TIPO_INVALIDO: El tipo de movimiento debe ser entrada o salida.".to_string());
    }
    if cantidad <= 0 {
        return Err("CANTIDAD_INVALIDA: La cantidad debe ser un número entero mayor a 0.".to_string());
    }
    let mut slot = state.bloquear()?;
    let conn = conexion_abierta(&mut slot)?;
    let tx = conn.transaction().map_err(db_error)?;

    let producto: Option<(i64, String)> = tx
        .query_row(
            "SELECT stock, nombre FROM productos WHERE id = ?1",
            [producto_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    let Some((stock, nombre)) = producto else {
        return Err("PRODUCTO_NO_EXISTE: El producto seleccionado ya no existe.".to_string());
    };
    if tipo == "salida" && stock < cantidad {
        return Err(format!(
            "STOCK_INSUFICIENTE: No hay stock suficiente de \"{nombre}\": disponibles {stock}, se intentan retirar {cantidad}."
        ));
    }

    registrar_movimiento_tx(&tx, producto_id, &tipo, cantidad, &motivo)?;
    let afectadas = if tipo == "entrada" {
        tx.execute(
            "UPDATE productos SET stock = stock + ?1 WHERE id = ?2",
            params![cantidad, producto_id],
        )
        .map_err(db_error)?
    } else {
        tx.execute(
            "UPDATE productos SET stock = stock - ?1 WHERE id = ?2 AND stock >= ?1",
            params![cantidad, producto_id],
        )
        .map_err(db_error)?
    };
    if afectadas != 1 {
        return Err("STOCK_INSUFICIENTE: El stock cambió durante la operación. Inténtalo de nuevo.".to_string());
    }
    tx.commit().map_err(db_error)?;
    Ok(())
}

/// Reasigna las ventas del cliente a otro cliente (o a Consumidor Final) y lo
/// elimina en una única transacción, sin borrar ventas ni detalles.
#[tauri::command]
pub fn eliminar_cliente_reasignando(
    id: i64,
    nuevo_cliente_id: Option<i64>,
    state: State<'_, DbState>,
) -> Result<(), String> {
    let mut slot = state.bloquear()?;
    let conn = conexion_abierta(&mut slot)?;
    let tx = conn.transaction().map_err(db_error)?;

    let existe: Option<i64> = tx
        .query_row("SELECT id FROM clientes WHERE id = ?1", [id], |row| row.get(0))
        .optional()
        .map_err(db_error)?;
    if existe.is_none() {
        return Err("CLIENTE_NO_EXISTE: El cliente indicado no existe.".to_string());
    }

    if let Some(destino) = nuevo_cliente_id {
        if destino == id {
            return Err("CLIENTE_INVALIDO: No se puede reasignar las ventas al mismo cliente que se elimina.".to_string());
        }
        let destino_existe: Option<i64> = tx
            .query_row("SELECT id FROM clientes WHERE id = ?1", [destino], |row| row.get(0))
            .optional()
            .map_err(db_error)?;
        if destino_existe.is_none() {
            return Err("CLIENTE_NO_EXISTE: El cliente destino ya no existe.".to_string());
        }
        tx.execute(
            "UPDATE ventas SET cliente_id = ?1 WHERE cliente_id = ?2",
            params![destino, id],
        )
        .map_err(db_error)?;
    } else {
        tx.execute("UPDATE ventas SET cliente_id = NULL WHERE cliente_id = ?1", [id])
            .map_err(db_error)?;
    }

    tx.execute("DELETE FROM clientes WHERE id = ?1", [id])
        .map_err(db_error)?;
    tx.commit().map_err(db_error)?;
    Ok(())
}

fn limpiar_opcional(valor: Option<String>) -> Option<String> {
    valor
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Crea un miembro con código consecutivo calculado dentro de la transacción.
///
/// Deuda técnica (M-03, para 3C): el consecutivo usa `COUNT(*) + 1`, por lo que
/// puede colisionar si se elimina un miembro intermedio. No se corrige aquí
/// para no ampliar el alcance de 3A/3B.
#[tauri::command]
pub fn crear_miembro(
    cliente: ClienteInput,
    fundacion_id: i64,
    prefijo: String,
    state: State<'_, DbState>,
) -> Result<i64, String> {
    let nombre = cliente.nombre.trim().to_string();
    if nombre.is_empty() {
        return Err("NOMBRE_REQUERIDO: El nombre del cliente es obligatorio.".to_string());
    }
    let mut slot = state.bloquear()?;
    let conn = conexion_abierta(&mut slot)?;
    let tx = conn.transaction().map_err(db_error)?;

    let total: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM clientes WHERE fundacion_id = ?1",
            [fundacion_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    let seq = total + 1;
    let prefijo_limpio = {
        let p = prefijo.trim().to_uppercase();
        if p.is_empty() { "MBR".to_string() } else { p.chars().take(4).collect() }
    };
    let codigo_miembro = format!("{}-{:03}", prefijo_limpio, seq);

    tx.execute(
        "INSERT INTO clientes (nombre, documento, telefono, correo, direccion, notas, tipo, datos_extra, fundacion_id, codigo_miembro)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'miembro', ?7, ?8, ?9)",
        params![
            nombre,
            limpiar_opcional(cliente.documento),
            cliente.telefono.unwrap_or_default().trim(),
            cliente.correo.unwrap_or_default().trim(),
            cliente.direccion.unwrap_or_default().trim(),
            cliente.notas.unwrap_or_default().trim(),
            limpiar_opcional(cliente.datos_extra).unwrap_or_else(|| "{}".to_string()),
            fundacion_id,
            codigo_miembro
        ],
    )
    .map_err(db_error)?;
    let id = tx.last_insert_rowid();
    tx.commit().map_err(db_error)?;
    Ok(id)
}

// ============================================================
//  Importación de facturas (fila atómica)
// ============================================================

fn checksum_ean8(base: &str) -> Result<String, String> {
    if base.len() != 7 || !base.chars().all(|c| c.is_ascii_digit()) {
        return Err("CODIGO_BASE_INVALIDO: El código base debe contener exactamente 7 dígitos.".to_string());
    }
    let mut suma = 0u32;
    for (i, ch) in base.chars().enumerate() {
        let digito = ch.to_digit(10).unwrap_or(0);
        let peso = if i % 2 == 0 { 3 } else { 1 };
        suma += digito * peso;
    }
    Ok(((10 - (suma % 10)) % 10).to_string())
}

fn generar_codigo_rcn_tx(tx: &Transaction<'_>) -> Result<String, String> {
    let max_consecutivo: Option<i64> = tx
        .query_row(
            "SELECT MAX(CAST(SUBSTR(codigo_barras, 3, 5) AS INTEGER))
             FROM productos
             WHERE codigo_barras LIKE '20%' AND LENGTH(codigo_barras) = 8",
            [],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    let consecutivo = max_consecutivo.unwrap_or(0) + 1;
    if consecutivo > 99999 {
        return Err("RCN_AGOTADO: Se agotaron los consecutivos internos EAN-8 (20 + 5 dígitos).".to_string());
    }
    let base = format!("20{:05}", consecutivo);
    let check = checksum_ean8(&base)?;
    Ok(format!("{base}{check}"))
}

/// Importa una fila de factura de forma atómica dentro de una transacción.
///
/// Nota de contrato (deuda documentada): el frontend valida la fila con
/// `erroresFila` antes de importar; Rust no replica todas esas validaciones.
/// En el path Tauri, los códigos duplicados se detectan por la restricción
/// `UNIQUE` de SQLite y el frontend los mapea a `CODIGO_DUPLICADO`.
fn importar_fila_factura_tx(
    tx: &Transaction<'_>,
    fila: &FilaImportacionInput,
) -> Result<i64, String> {
    if fila.clave.trim().is_empty() {
        return Err("FACTURA_INVALIDA: La fila no tiene una clave de importación.".to_string());
    }

    let progreso: Option<(String, Option<i64>)> = tx
        .query_row(
            "SELECT estado, producto_id FROM importaciones_factura WHERE clave = ?1",
            [&fila.clave],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    if let Some((estado, producto_id)) = progreso {
        if estado == "completado" {
            if let Some(id) = producto_id {
                return Ok(id);
            }
        }
        return Err(format!(
            "IMPORTACION_INCIERTA: La fila \"{}\" tuvo una escritura interrumpida. Revise su stock e historial en Inventario antes de retirarla de esta importación. No se volverá a aplicar automáticamente.",
            fila.nombre
        ));
    }

    let nombre = fila.nombre.trim();
    if nombre.is_empty() {
        return Err("FACTURA_INVALIDA: El nombre del producto es obligatorio.".to_string());
    }
    let cantidad = fila.cantidad.unwrap_or(0);
    if cantidad <= 0 {
        return Err("FACTURA_INVALIDA: La cantidad debe ser mayor a 0.".to_string());
    }

    // Reserva persistente dentro de la misma transacción.
    tx.execute(
        "INSERT INTO importaciones_factura (clave, estado, nombre, cantidad) VALUES (?1, 'procesando', ?2, ?3)",
        params![fila.clave, nombre, cantidad],
    )
    .map_err(db_error)?;

    let producto_id = if let Some(id) = fila.producto_id {
        let existe: Option<i64> = tx
            .query_row("SELECT id FROM productos WHERE id = ?1", [id], |row| row.get(0))
            .optional()
            .map_err(db_error)?;
        if existe.is_none() {
            return Err(format!(
                "PRODUCTO_NO_EXISTE: El producto asociado (ID {id}) ya no existe."
            ));
        }
        tx.execute(
            "UPDATE productos SET stock = stock + ?1 WHERE id = ?2",
            params![cantidad, id],
        )
        .map_err(db_error)?;
        registrar_movimiento_tx(tx, id, "entrada", cantidad, "Importación de factura")?;
        id
    } else {
        let precio_venta = fila
            .precio_venta
            .filter(|v| v.is_finite() && *v > 0.0)
            .ok_or_else(|| "FACTURA_INVALIDA: El precio de venta debe ser mayor a 0.".to_string())?;
        let precio_compra = fila
            .precio_compra
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(|| "FACTURA_INVALIDA: El precio de compra es inválido.".to_string())?;
        let codigo = match fila.codigo_barras.as_deref().map(str::trim) {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => generar_codigo_rcn_tx(tx)?,
        };
        let nombre_etiqueta = fila
            .nombre_etiqueta
            .as_deref()
            .map(|n| n.trim().chars().take(16).collect::<String>())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| nombre.chars().take(16).collect());
        let categoria = fila
            .categoria
            .as_deref()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| "Sin Categoría".to_string());
        tx.execute(
            "INSERT INTO productos (codigo_barras, nombre, nombre_etiqueta, categoria, precio_compra, precio_venta, stock, stock_minimo)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)",
            params![
                codigo,
                nombre,
                nombre_etiqueta,
                categoria,
                monto2(precio_compra),
                monto2(precio_venta),
                cantidad
            ],
        )
        .map_err(db_error)?;
        let id = tx.last_insert_rowid();
        registrar_movimiento_tx(tx, id, "entrada", cantidad, "Importación de factura")?;
        id
    };

    tx.execute(
        "UPDATE importaciones_factura SET estado = 'completado', producto_id = ?1 WHERE clave = ?2",
        params![producto_id, fila.clave],
    )
    .map_err(db_error)?;
    Ok(producto_id)
}

#[tauri::command]
pub fn importar_fila_factura(
    fila: FilaImportacionInput,
    state: State<'_, DbState>,
) -> Result<i64, String> {
    let mut slot = state.bloquear()?;
    let conn = conexion_abierta(&mut slot)?;
    let tx = conn.transaction().map_err(db_error)?;
    let producto_id = importar_fila_factura_tx(&tx, &fila)?;
    tx.commit().map_err(db_error)?;
    Ok(producto_id)
}

// ============================================================
//  Respaldos y restauración
// ============================================================

fn ruta_por_defecto(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("RESPALDO_ERROR: No se pudo resolver app_config_dir: {e}"))?;
    Ok(dir.join("respaldos"))
}

#[tauri::command]
pub fn ruta_respaldo_por_defecto(app: AppHandle) -> Result<String, String> {
    let dir = ruta_por_defecto(&app)?;
    fs::create_dir_all(&dir).map_err(|e| {
        format!(
            "RESPALDO_ERROR: No se pudo crear la carpeta de respaldos '{}': {e}",
            dir.display()
        )
    })?;
    Ok(dir.to_string_lossy().to_string())
}

fn es_nombre_respaldo(nombre: &str) -> bool {
    nombre.starts_with("inventario-") && (nombre.ends_with(".db.gz") || nombre.ends_with(".db"))
}

fn archivo_temporal(prefijo: &str) -> PathBuf {
    let n = CONTADOR_TEMPORALES.fetch_add(1, Ordering::SeqCst);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "magaji_{prefijo}_{}_{}_{}.db",
        std::process::id(),
        millis,
        n
    ))
}

fn ruta_sqlite(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn verificar_integridad(conn: &Connection) -> Result<(), String> {
    let resultado: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(db_error)?;
    if !resultado.eq_ignore_ascii_case("ok") {
        return Err(format!(
            "DB_INTEGRIDAD: La verificación de integridad de SQLite falló: {resultado}"
        ));
    }
    Ok(())
}

fn siguiente_nombre_respaldo(carpeta: &Path, ts: &str, sufijo: Option<&str>) -> PathBuf {
    let base = match sufijo {
        Some(s) if !s.is_empty() => format!("inventario-{ts}-{s}"),
        _ => format!("inventario-{ts}"),
    };
    let mut candidato = carpeta.join(format!("{base}.db.gz"));
    let mut n = 1;
    while candidato.exists() {
        candidato = carpeta.join(format!("{base}-{n}.db.gz"));
        n += 1;
    }
    candidato
}

fn rotar_respaldos(carpeta: &Path, limite: usize) {
    if limite == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(carpeta) else {
        return;
    };
    let mut nombres: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| es_nombre_respaldo(n))
        .collect();
    nombres.sort();
    let sobrantes = nombres.len().saturating_sub(limite);
    for nombre in nombres.into_iter().take(sobrantes) {
        let _ = fs::remove_file(carpeta.join(nombre));
    }
}

fn crear_respaldo_conn(
    conn: &Connection,
    carpeta: &Path,
    sufijo: Option<&str>,
    limite: Option<usize>,
) -> Result<String, String> {
    fs::create_dir_all(carpeta).map_err(|e| {
        format!(
            "RESPALDO_ERROR: No se pudo crear la carpeta '{}': {e}",
            carpeta.display()
        )
    })?;
    verificar_integridad(conn)?;

    let snap = archivo_temporal("snap");
    let snap_sql = ruta_sqlite(&snap);
    let _ = fs::remove_file(&snap);
    let vacuumsql = format!("VACUUM INTO '{}'", snap_sql.replace('\'', "''"));
    if let Err(e) = conn.execute_batch(&vacuumsql) {
        let _ = fs::remove_file(&snap);
        return Err(format!("RESPALDO_ERROR: No se pudo crear el snapshot: {e}"));
    }

    let validacion = (|| -> Result<(), String> {
        let snap_conn = Connection::open(&snap)
            .map_err(|e| format!("RESPALDO_ERROR: No se pudo abrir el snapshot: {e}"))?;
        verificar_integridad(&snap_conn)
    })();
    if let Err(e) = validacion {
        let _ = fs::remove_file(&snap);
        return Err(e);
    }

    let ts: String = conn
        .query_row("SELECT strftime('%Y-%m-%dT%H-%M-%S', 'now')", [], |row| row.get(0))
        .map_err(db_error)?;
    let destino = siguiente_nombre_respaldo(carpeta, &ts, sufijo);
    let nombre = destino
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("inventario.db.gz")
        .to_string();

    let compresion = (|| -> Result<(), String> {
        let entrada = File::open(&snap)
            .map_err(|e| format!("RESPALDO_ERROR: No se pudo leer el snapshot: {e}"))?;
        let salida = File::create(&destino)
            .map_err(|e| format!("RESPALDO_ERROR: No se pudo crear '{}': {e}", destino.display()))?;
        let mut encoder = GzEncoder::new(salida, Compression::default());
        io::copy(&mut io::BufReader::new(entrada), &mut encoder)
            .map_err(|e| format!("RESPALDO_ERROR: No se pudo comprimir el respaldo: {e}"))?;
        encoder
            .finish()
            .map_err(|e| format!("RESPALDO_ERROR: No se pudo finalizar el respaldo: {e}"))?;
        Ok(())
    })();
    let _ = fs::remove_file(&snap);
    compresion?;

    if let Some(limite) = limite {
        rotar_respaldos(carpeta, limite.max(1));
    }
    Ok(nombre)
}

/// Crea un snapshot íntegro (VACUUM INTO + integrity_check), lo comprime en
/// gzip y rota los respaldos antiguos.
#[tauri::command]
pub fn crear_respaldo_bd(
    app: AppHandle,
    carpeta: String,
    limite: Option<usize>,
    state: State<'_, DbState>,
) -> Result<String, String> {
    let dir = if carpeta.trim().is_empty() {
        ruta_por_defecto(&app)?
    } else {
        PathBuf::from(carpeta.trim())
    };
    let slot = state.bloquear()?;
    let conn = slot.as_ref().ok_or_else(|| {
        "DB_ERROR: La conexión a la base de datos está cerrada. Reinicia la aplicación.".to_string()
    })?;
    crear_respaldo_conn(conn, &dir, None, limite)
}

fn ruta_journal(db_path: &Path, sufijo: &str) -> PathBuf {
    let mut ruta = db_path.as_os_str().to_os_string();
    ruta.push(sufijo);
    PathBuf::from(ruta)
}

fn ruta_bak_unica(db_path: &Path) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let nombre = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("inventario.db");
    let base = format!("{nombre}.bak-{ts}");
    let mut candidato = db_path.with_file_name(&base);
    let mut n = 1;
    while candidato.exists() {
        candidato = db_path.with_file_name(format!("{base}-{n}"));
        n += 1;
    }
    candidato
}

/// Ejecuta `wal_checkpoint(TRUNCATE)` y verifica que el archivo `-wal` queda
/// vacío (0 bytes o inexistente). Devuelve false si hay conexiones ocupando el
/// WAL, en cuyo caso la restauración en línea no es segura.
fn vaciar_wal(conn: &Connection, db_path: &Path) -> Result<bool, String> {
    let (busy, log, checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|e| format!("RESPALDO_ERROR: No se pudo ejecutar wal_checkpoint(TRUNCATE): {e}"))?;
    if busy != 0 || checkpointed < log {
        return Ok(false);
    }
    match fs::metadata(ruta_journal(db_path, "-wal")) {
        Ok(meta) => Ok(meta.len() == 0),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(_) => Ok(false),
    }
}

fn configurar_conexion_restaurada(conn: &Connection) -> Result<(), String> {
    conn.busy_timeout(Duration::from_secs(5)).map_err(db_error)?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")
        .map_err(|e| format!("RESPALDO_ERROR: No se pudieron reactivar los PRAGMAs: {e}"))?;
    verificar_integridad(conn)
}

/// Restaura la base activa desde un respaldo validado.
///
/// Estrategia (elegida por robustez en Windows):
/// 1. Vacía el WAL con `PRAGMA wal_checkpoint(TRUNCATE)` y exige que `-wal`
///    quede en 0 bytes/inexistente antes de tocar la conexión viva.
/// 2. Intenta la API de backup de SQLite (`Backup::run_to_completion`) sobre la
///    conexión viva, que es atómica y preserva PRAGMAs. En Windows, con el pool
///    de `tauri-plugin-sql` y WAL activo, esta operación puede fallar por
///    bloqueo de archivo; por eso siempre hay un fallback de archivo.
/// 3. Fallback: cierra/dropea la conexión `rusqlite`, renombra `inventario.db`
///    a `.bak-<timestamp>`, copia el archivo descomprimido y validado, elimina
///    `-wal`/`-shm`, reabre aplicando `journal_mode=WAL`, `foreign_keys=ON` y
///    `busy_timeout=5000`, y verifica `integrity_check`. Ante cualquier fallo
///    restaura el `.bak` y devuelve error. El respaldo preventivo
///    `pre-restauracion` ya se creó antes de todo esto.
fn restaurar_respaldo_conn(
    slot: &mut Option<Connection>,
    db_path: &Path,
    archivo: &Path,
    carpeta_previa: &Path,
    limite_rotacion: Option<usize>,
) -> Result<String, String> {
    if !archivo.is_file() {
        return Err(format!(
            "RESPALDO_ERROR: El archivo de respaldo '{}' no existe.",
            archivo.display()
        ));
    }
    let temporal = archivo_temporal("restore");
    let resultado = (|| -> Result<String, String> {
        // Descomprimir (si aplica) a un archivo SQLite temporal.
        {
            let entrada = File::open(archivo)
                .map_err(|e| format!("RESPALDO_ERROR: No se pudo abrir el respaldo: {e}"))?;
            let mut salida = File::create(&temporal)
                .map_err(|e| format!("RESPALDO_ERROR: No se pudo crear archivo temporal: {e}"))?;
            let es_gzip = archivo
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("gz"))
                .unwrap_or(false);
            if es_gzip {
                let mut decoder = GzDecoder::new(entrada);
                io::copy(&mut decoder, &mut salida)
                    .map_err(|e| format!("RESPALDO_ERROR: El respaldo gzip está dañado: {e}"))?;
            } else {
                io::copy(&mut io::BufReader::new(entrada), &mut salida)
                    .map_err(|e| format!("RESPALDO_ERROR: No se pudo copiar el respaldo: {e}"))?;
            }
        }

        // Validar integridad antes de tocar la base activa.
        {
            let origen = Connection::open(&temporal)
                .map_err(|e| format!("RESPALDO_ERROR: El respaldo no es una base SQLite válida: {e}"))?;
            verificar_integridad(&origen)?;
        }

        // Respaldo preventivo del estado actual antes de restaurar.
        let nombre_previo = {
            let conn = conexion_abierta(slot)?;
            crear_respaldo_conn(
                conn,
                carpeta_previa,
                Some("pre-restauracion"),
                limite_rotacion,
            )?
        };

        // Paso 1: vaciar el WAL antes de intentar el backup en línea.
        let wal_vacio = {
            let conn = conexion_abierta(slot)?;
            vaciar_wal(conn, db_path)?
        };

        // Paso 2: intento en línea sobre la conexión viva.
        let intento_online = if wal_vacio {
            let conn = conexion_abierta(slot)?;
            (|| -> Result<(), String> {
                let origen = Connection::open(&temporal)
                    .map_err(|e| format!("RESPALDO_ERROR: No se pudo abrir el respaldo: {e}"))?;
                {
                    let backup = Backup::new(&origen, conn)
                        .map_err(|e| format!("RESPALDO_ERROR: No se pudo iniciar la restauración: {e}"))?;
                    backup
                        .run_to_completion(100, Duration::from_millis(20), None)
                        .map_err(|e| format!("RESPALDO_ERROR: Falló la restauración en línea: {e}"))?;
                }
                configurar_conexion_restaurada(conn)?;
                Ok(())
            })()
        } else {
            Err("RESPALDO_ERROR: El WAL no quedó vacío tras wal_checkpoint(TRUNCATE).".to_string())
        };

        if intento_online.is_ok() {
            return Ok(nombre_previo);
        }
        let error_online = intento_online
            .err()
            .unwrap_or_else(|| "error desconocido".to_string());

        // Paso 3: fallback por archivo. Primero cerrar la conexión rusqlite
        // para liberar el handle del archivo (especialmente en Windows).
        *slot = None;

        let wal_path = ruta_journal(db_path, "-wal");
        let shm_path = ruta_journal(db_path, "-shm");
        let bak = ruta_bak_unica(db_path);
        let mut movido_original = false;
        let mut fallo_archivo: Option<String> = None;

        if db_path.exists() {
            match fs::rename(db_path, &bak) {
                Ok(()) => movido_original = true,
                Err(e) => {
                    fallo_archivo = Some(format!(
                        "No se pudo apartar la base actual a '{}': {e}",
                        bak.display()
                    ));
                }
            }
        }

        if fallo_archivo.is_none() {
            if let Err(e) = fs::copy(&temporal, db_path) {
                fallo_archivo = Some(format!(
                    "No se pudo copiar el respaldo descomprimido a '{}': {e}",
                    db_path.display()
                ));
            }
        }

        if fallo_archivo.is_none() {
            for (ruta, nombre) in [(&wal_path, "-wal"), (&shm_path, "-shm")] {
                match fs::remove_file(ruta) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        fallo_archivo = Some(format!(
                            "No se pudo eliminar el archivo auxiliar {nombre}: {e}"
                        ));
                        break;
                    }
                }
            }
        }

        if fallo_archivo.is_none() {
            match abrir_conexion(db_path) {
                Ok(nueva) => match verificar_integridad(&nueva) {
                    Ok(()) => {
                        *slot = Some(nueva);
                        let _ = fs::remove_file(&bak);
                        return Ok(nombre_previo);
                    }
                    Err(e) => fallo_archivo = Some(e),
                },
                Err(e) => fallo_archivo = Some(e),
            }
        }

        // Fallback falló: restaurar el estado previo y devolver error claro.
        let error_archivo = fallo_archivo
            .unwrap_or_else(|| "error desconocido en el fallback por archivo".to_string());
        if movido_original {
            let _ = fs::remove_file(db_path);
            let _ = fs::remove_file(&wal_path);
            let _ = fs::remove_file(&shm_path);
            if let Err(e) = fs::rename(&bak, db_path) {
                return Err(format!(
                    "RESPALDO_ERROR: Falló la restauración ({error_online}) y tampoco se pudo recuperar el .bak '{}': {e}",
                    bak.display()
                ));
            }
        }

        match abrir_conexion(db_path).and_then(|conn| {
            verificar_integridad(&conn)?;
            Ok(conn)
        }) {
            Ok(conn) => *slot = Some(conn),
            Err(e) => {
                return Err(format!(
                    "RESPALDO_ERROR: Falló la restauración ({error_online} / {error_archivo}) y no se pudo reabrir la base previa: {e}"
                ));
            }
        }

        Err(format!(
            "RESPALDO_ERROR: Falló la restauración en línea ({error_online}) y el fallback por archivo ({error_archivo}). Se conservó la base anterior."
        ))
    })();
    let _ = fs::remove_file(&temporal);
    resultado
}

/// Restaura la base activa desde un archivo `.db.gz` (o `.db`) validado,
/// creando antes un respaldo preventivo del estado actual.
#[tauri::command]
pub fn restaurar_respaldo(
    app: AppHandle,
    ruta: String,
    state: State<'_, DbState>,
) -> Result<String, String> {
    let archivo = PathBuf::from(ruta.trim());
    let carpeta_previa = ruta_por_defecto(&app)?;
    let mut slot = state.bloquear()?;
    restaurar_respaldo_conn(
        &mut slot,
        &state.ruta,
        &archivo,
        &carpeta_previa,
        Some(30),
    )
}

#[tauri::command]
pub fn listar_respaldos_bd(carpeta: String) -> Result<Vec<RespaldoInfo>, String> {
    if carpeta.trim().is_empty() {
        return Ok(Vec::new());
    }
    let dir = Path::new(carpeta.trim());
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("RESPALDO_ERROR: No se pudo leer la carpeta de respaldos: {e}"))?;
    let mut resultado = Vec::new();
    for entry in entries.flatten() {
        let Ok(nombre) = entry.file_name().into_string() else {
            continue;
        };
        if !es_nombre_respaldo(&nombre) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let fecha = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        resultado.push(RespaldoInfo {
            nombre,
            ruta: entry.path().to_string_lossy().to_string(),
            fecha,
            tamano_bytes: meta.len(),
        });
    }
    resultado.sort_by(|a, b| b.fecha.cmp(&a.fecha).then_with(|| b.nombre.cmp(&a.nombre)));
    Ok(resultado)
}

#[tauri::command]
pub fn eliminar_respaldo_bd(ruta: String) -> Result<(), String> {
    let path = PathBuf::from(ruta.trim());
    let Some(nombre) = path.file_name().and_then(|n| n.to_str()) else {
        return Err("RESPALDO_ERROR: Ruta de respaldo inválida.".to_string());
    };
    if !es_nombre_respaldo(nombre) {
        return Err("RESPALDO_ERROR: El archivo indicado no es un respaldo de inventario.".to_string());
    }
    fs::remove_file(&path)
        .map_err(|e| format!("RESPALDO_ERROR: No se pudo eliminar el respaldo: {e}"))
}

// ============================================================
//  Pruebas unitarias (SQLite en memoria / temporal)
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn conexion_prueba() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        migrar(&mut conn).unwrap();
        conn
    }

    fn insertar_producto(conn: &Connection, nombre: &str, precio: f64, stock: i64) -> i64 {
        let n = CONTADOR_TEMPORALES.fetch_add(1, Ordering::SeqCst);
        conn.execute(
            "INSERT INTO productos (codigo_barras, nombre, nombre_etiqueta, categoria, precio_compra, precio_venta, stock, stock_minimo)
             VALUES (?1, ?2, ?3, 'Prueba', 1000, ?4, ?5, 1)",
            params![format!("TEST{n}"), nombre, nombre, precio, stock],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn venta_input(items: Vec<(i64, i64)>, descuento: f64) -> VentaInput {
        VentaInput {
            total: 1.0, // debe ignorarse
            descuento,
            cliente_id: None,
            items: items
                .into_iter()
                .map(|(producto_id, cantidad)| ItemVentaInput {
                    producto_id,
                    cantidad,
                    precio_unitario: 0.01, // debe ignorarse
                    subtotal: 0.02,          // debe ignorarse
                })
                .collect(),
        }
    }

    #[test]
    fn migracion_legacy_agrega_columnas_y_version() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE productos (id INTEGER PRIMARY KEY AUTOINCREMENT, codigo_barras TEXT UNIQUE NOT NULL, nombre TEXT NOT NULL, categoria TEXT, precio_compra REAL NOT NULL, precio_venta REAL NOT NULL, stock INTEGER NOT NULL DEFAULT 0, stock_minimo INTEGER NOT NULL DEFAULT 5);
             CREATE TABLE clientes (id INTEGER PRIMARY KEY AUTOINCREMENT, nombre TEXT NOT NULL, documento TEXT UNIQUE, telefono TEXT, correo TEXT, direccion TEXT, notas TEXT);
             CREATE TABLE ventas (id INTEGER PRIMARY KEY AUTOINCREMENT, fecha DATETIME DEFAULT CURRENT_TIMESTAMP, total REAL NOT NULL, descuento REAL DEFAULT 0, cliente_id INTEGER);
             CREATE TABLE venta_detalles (id INTEGER PRIMARY KEY AUTOINCREMENT, venta_id INTEGER NOT NULL, producto_id INTEGER NOT NULL, cantidad INTEGER NOT NULL, precio_unitario REAL NOT NULL, subtotal REAL NOT NULL);
             CREATE TABLE fundaciones (id INTEGER PRIMARY KEY AUTOINCREMENT, nombre TEXT NOT NULL UNIQUE, documento TEXT, telefono TEXT, correo TEXT, direccion TEXT, notas TEXT);
             CREATE TABLE movimientos_inventario (id INTEGER PRIMARY KEY AUTOINCREMENT, producto_id INTEGER NOT NULL, tipo TEXT NOT NULL, cantidad INTEGER NOT NULL, motivo TEXT, fecha DATETIME DEFAULT (datetime('now', 'localtime')));
             INSERT INTO ventas (total, descuento) VALUES (1000, 0);",
        )
        .unwrap();

        migrar(&mut conn).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let estado: String = conn
            .query_row("SELECT estado FROM ventas WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(estado, "vigente");
        for (tabla, columna) in [
            ("productos", "nombre_etiqueta"),
            ("clientes", "tipo"),
            ("clientes", "datos_extra"),
            ("clientes", "fundacion_id"),
            ("clientes", "codigo_miembro"),
            ("ventas", "fecha_anulacion"),
            ("ventas", "motivo_anulacion"),
            ("ventas", "usuario_anulacion"),
            ("movimientos_inventario", "usuario"),
        ] {
            assert!(
                columna_existe_en_conn(&conn, tabla, columna),
                "falta {tabla}.{columna}"
            );
        }
        // Idempotente.
        migrar(&mut conn).unwrap();
    }

    fn columna_existe_en_conn(conn: &Connection, tabla: &str, columna: &str) -> bool {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({tabla})")).unwrap();
        let nombres: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        nombres.iter().any(|n| n.eq_ignore_ascii_case(columna))
    }

    #[test]
    fn registrar_venta_recalcula_precios_y_valida_descuento() {
        let mut conn = conexion_prueba();
        let p1 = insertar_producto(&conn, "Arroz", 5000.0, 10);

        let tx = conn.transaction().unwrap();
        let id = registrar_venta_tx(&tx, &venta_input(vec![(p1, 2)], 1000.0)).unwrap();
        tx.commit().unwrap();

        let (total, descuento, estado): (f64, f64, String) = conn
            .query_row(
                "SELECT total, descuento, estado FROM ventas WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(total, 9000.0);
        assert_eq!(descuento, 1000.0);
        assert_eq!(estado, "vigente");

        let (cantidad, precio, subtotal): (i64, f64, f64) = conn
            .query_row(
                "SELECT cantidad, precio_unitario, subtotal FROM venta_detalles WHERE venta_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        // El precio unitario 0.01 y subtotal 0.02 enviados por el frontend se ignoraron.
        assert_eq!(cantidad, 2);
        assert_eq!(precio, 5000.0);
        assert_eq!(subtotal, 10000.0);
        let stock: i64 = conn
            .query_row("SELECT stock FROM productos WHERE id = ?1", [p1], |r| r.get(0))
            .unwrap();
        assert_eq!(stock, 8);

        // Descuento mayor al subtotal se rechaza y no crea venta.
        let tx = conn.transaction().unwrap();
        let err = registrar_venta_tx(&tx, &venta_input(vec![(p1, 1)], 5000.01)).unwrap_err();
        assert!(err.starts_with("DESCUENTO_INVALIDO:"));
        drop(tx);

        // Descuento negativo se rechaza.
        let tx = conn.transaction().unwrap();
        let err = registrar_venta_tx(&tx, &venta_input(vec![(p1, 1)], -1.0)).unwrap_err();
        assert!(err.starts_with("DESCUENTO_INVALIDO:"));
        drop(tx);

        let total_ventas: i64 = conn
            .query_row("SELECT COUNT(*) FROM ventas", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total_ventas, 1);
    }

    #[test]
    fn registrar_venta_rechaza_stock_insuficiente_y_hace_rollback() {
        let mut conn = conexion_prueba();
        let p1 = insertar_producto(&conn, "Leche", 3000.0, 2);
        let tx = conn.transaction().unwrap();
        let err = registrar_venta_tx(&tx, &venta_input(vec![(p1, 3)], 0.0)).unwrap_err();
        assert!(err.starts_with("STOCK_INSUFICIENTE:"));
        drop(tx);

        let (stock, ventas, movs): (i64, i64, i64) = (
            conn.query_row("SELECT stock FROM productos WHERE id = ?1", [p1], |r| r.get(0))
                .unwrap(),
            conn.query_row("SELECT COUNT(*) FROM ventas", [], |r| r.get(0))
                .unwrap(),
            conn.query_row("SELECT COUNT(*) FROM movimientos_inventario", [], |r| r.get(0))
                .unwrap(),
        );
        assert_eq!((stock, ventas, movs), (2, 0, 0));
    }

    #[test]
    fn fallo_en_detalle_revierte_toda_la_venta() {
        let mut conn = conexion_prueba();
        let p1 = insertar_producto(&conn, "Uno", 1000.0, 5);
        let p2 = insertar_producto(&conn, "Dos", 2000.0, 5);
        conn.execute_batch(
            "CREATE TRIGGER fallo_detalle BEFORE INSERT ON venta_detalles
             WHEN NEW.producto_id = 2
             BEGIN SELECT RAISE(ABORT, 'fallo simulado'); END;",
        )
        .unwrap();

        let tx = conn.transaction().unwrap();
        let err = registrar_venta_tx(&tx, &venta_input(vec![(p1, 1), (p2, 1)], 0.0)).unwrap_err();
        assert!(err.contains("fallo simulado"));
        drop(tx);

        let ventas: i64 = conn
            .query_row("SELECT COUNT(*) FROM ventas", [], |r| r.get(0))
            .unwrap();
        let movs: i64 = conn
            .query_row("SELECT COUNT(*) FROM movimientos_inventario", [], |r| r.get(0))
            .unwrap();
        let stocks: Vec<i64> = conn
            .prepare("SELECT stock FROM productos ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(ventas, 0);
        assert_eq!(movs, 0);
        assert_eq!(stocks, vec![5, 5]);
    }

    #[test]
    fn anular_venta_conserva_registros_y_audita() {
        let mut conn = conexion_prueba();
        let p1 = insertar_producto(&conn, "Azucar", 4000.0, 10);
        let tx = conn.transaction().unwrap();
        let venta_id = registrar_venta_tx(&tx, &venta_input(vec![(p1, 3)], 500.0)).unwrap();
        tx.commit().unwrap();

        let tx = conn.transaction().unwrap();
        anular_venta_tx(&tx, venta_id, Some("Cliente desistió"), Some("Admin")).unwrap();
        tx.commit().unwrap();

        let (estado, fecha, motivo, usuario, total, descuento): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            f64,
            f64,
        ) = conn
            .query_row(
                "SELECT estado, fecha_anulacion, motivo_anulacion, usuario_anulacion, total, descuento FROM ventas WHERE id = ?1",
                [venta_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(estado, "anulada");
        assert!(fecha.is_some());
        assert_eq!(motivo.as_deref(), Some("Cliente desistió"));
        assert_eq!(usuario.as_deref(), Some("Admin"));
        assert_eq!(total, 11500.0);
        assert_eq!(descuento, 500.0);

        let detalles: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM venta_detalles WHERE venta_id = ?1",
                [venta_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(detalles, 1);
        let stock: i64 = conn
            .query_row("SELECT stock FROM productos WHERE id = ?1", [p1], |r| r.get(0))
            .unwrap();
        assert_eq!(stock, 10);
        let entradas: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM movimientos_inventario WHERE tipo = 'entrada' AND motivo LIKE 'Anulación venta%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(entradas, 1);

        // Segunda anulación rechazada sin volver a sumar stock.
        let tx = conn.transaction().unwrap();
        let err = anular_venta_tx(&tx, venta_id, None, None).unwrap_err();
        assert!(err.starts_with("VENTA_YA_ANULADA:"));
        drop(tx);
        let stock: i64 = conn
            .query_row("SELECT stock FROM productos WHERE id = ?1", [p1], |r| r.get(0))
            .unwrap();
        assert_eq!(stock, 10);
    }

    #[test]
    fn actualizar_venta_ignora_cantidad_anterior_y_precio_del_frontend() {
        let mut conn = conexion_prueba();
        let p1 = insertar_producto(&conn, "Cafe", 6000.0, 10);
        let p2 = insertar_producto(&conn, "Te", 2500.0, 10);
        let p3 = insertar_producto(&conn, "Galleta", 1500.0, 10);

        let tx = conn.transaction().unwrap();
        let venta_id = registrar_venta_tx(&tx, &venta_input(vec![(p1, 2), (p2, 1)], 0.0)).unwrap();
        tx.commit().unwrap();
        let detalle_ids: HashMap<i64, i64> = conn
            .prepare("SELECT producto_id, id FROM venta_detalles WHERE venta_id = ?1")
            .unwrap()
            .query_map([venta_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();

        let tx = conn.transaction().unwrap();
        let actualizacion = VentaActualizarInput {
            venta_id,
            cliente_id: None,
            descuento: 1000.0,
            items: vec![
                // Aumenta 2 -> 3; miente con cantidad_anterior y precio.
                ItemActualizarInput {
                    id: detalle_ids[&p1],
                    producto_id: p1,
                    cantidad_nueva: 3,
                    cantidad_anterior: 999,
                    precio_unitario: 1.0,
                },
                // Elimina la línea de p2.
                ItemActualizarInput {
                    id: detalle_ids[&p2],
                    producto_id: p2,
                    cantidad_nueva: 0,
                    cantidad_anterior: 0,
                    precio_unitario: 1.0,
                },
                // Agrega p3.
                ItemActualizarInput {
                    id: 0,
                    producto_id: p3,
                    cantidad_nueva: 2,
                    cantidad_anterior: 0,
                    precio_unitario: 1.0,
                },
            ],
        };
        actualizar_venta_tx(&tx, &actualizacion).unwrap();
        tx.commit().unwrap();

        // Subtotal: 3*6000 + 2*1500 = 21000; total = 20000.
        let (total, descuento): (f64, f64) = conn
            .query_row(
                "SELECT total, descuento FROM ventas WHERE id = ?1",
                [venta_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(total, 20000.0);
        assert_eq!(descuento, 1000.0);

        let lineas: Vec<(i64, i64, f64, f64)> = conn
            .prepare("SELECT producto_id, cantidad, precio_unitario, subtotal FROM venta_detalles WHERE venta_id = ?1 ORDER BY producto_id")
            .unwrap()
            .query_map([venta_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            lineas,
            vec![(p1, 3, 6000.0, 18000.0), (p3, 2, 1500.0, 3000.0)]
        );
        let stocks: Vec<i64> = conn
            .prepare("SELECT stock FROM productos ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(stocks, vec![7, 10, 8]);
    }

    #[test]
    fn actualizar_venta_rechaza_detalle_de_otra_venta_y_edicion_obsoleta() {
        let mut conn = conexion_prueba();
        let p1 = insertar_producto(&conn, "A", 1000.0, 10);
        let p2 = insertar_producto(&conn, "B", 2000.0, 10);

        let tx = conn.transaction().unwrap();
        let v1 = registrar_venta_tx(&tx, &venta_input(vec![(p1, 1)], 0.0)).unwrap();
        let v2 = registrar_venta_tx(&tx, &venta_input(vec![(p2, 1)], 0.0)).unwrap();
        tx.commit().unwrap();
        let detalle_v2: i64 = conn
            .query_row(
                "SELECT id FROM venta_detalles WHERE venta_id = ?1",
                [v2],
                |r| r.get(0),
            )
            .unwrap();
        let detalle_v1: i64 = conn
            .query_row(
                "SELECT id FROM venta_detalles WHERE venta_id = ?1",
                [v1],
                |r| r.get(0),
            )
            .unwrap();

        // ID de detalle de otra venta.
        let tx = conn.transaction().unwrap();
        let err = actualizar_venta_tx(
            &tx,
            &VentaActualizarInput {
                venta_id: v1,
                cliente_id: None,
                descuento: 0.0,
                items: vec![ItemActualizarInput {
                    id: detalle_v2,
                    producto_id: p2,
                    cantidad_nueva: 1,
                    cantidad_anterior: 0,
                    precio_unitario: 0.0,
                }],
            },
        )
        .unwrap_err();
        assert!(err.starts_with("DETALLE_NO_PERTENECE:"));
        drop(tx);

        // Edición obsoleta: falta una línea existente.
        let tx = conn.transaction().unwrap();
        let err = actualizar_venta_tx(
            &tx,
            &VentaActualizarInput {
                venta_id: v1,
                cliente_id: None,
                descuento: 0.0,
                items: vec![],
            },
        )
        .unwrap_err();
        assert!(err.starts_with("VENTA_SIN_DETALLES:"));
        drop(tx);

        let tx = conn.transaction().unwrap();
        let err = actualizar_venta_tx(
            &tx,
            &VentaActualizarInput {
                venta_id: v1,
                cliente_id: None,
                descuento: 0.0,
                items: vec![ItemActualizarInput {
                    id: detalle_v1 + 9999,
                    producto_id: p1,
                    cantidad_nueva: 1,
                    cantidad_anterior: 0,
                    precio_unitario: 0.0,
                }],
            },
        )
        .unwrap_err();
        assert!(err.starts_with("DETALLE_NO_PERTENECE:"));
        drop(tx);

        // Descuento mayor al subtotal rechazado.
        let tx = conn.transaction().unwrap();
        let err = actualizar_venta_tx(
            &tx,
            &VentaActualizarInput {
                venta_id: v1,
                cliente_id: None,
                descuento: 5000.0,
                items: vec![ItemActualizarInput {
                    id: detalle_v1,
                    producto_id: p1,
                    cantidad_nueva: 1,
                    cantidad_anterior: 0,
                    precio_unitario: 0.0,
                }],
            },
        )
        .unwrap_err();
        assert!(err.starts_with("DESCUENTO_INVALIDO:"));
        drop(tx);

        // Venta anulada no editable.
        let tx = conn.transaction().unwrap();
        anular_venta_tx(&tx, v1, Some("prueba"), Some("Admin")).unwrap();
        tx.commit().unwrap();
        let tx = conn.transaction().unwrap();
        let err = actualizar_venta_tx(
            &tx,
            &VentaActualizarInput {
                venta_id: v1,
                cliente_id: None,
                descuento: 0.0,
                items: vec![ItemActualizarInput {
                    id: detalle_v1,
                    producto_id: p1,
                    cantidad_nueva: 1,
                    cantidad_anterior: 0,
                    precio_unitario: 0.0,
                }],
            },
        )
        .unwrap_err();
        assert!(err.starts_with("VENTA_ANULADA:"));
    }

    #[test]
    fn respaldo_y_restauracion_conservan_integridad() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("inventario.db");
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        migrar(&mut conn).unwrap();
        let p1 = insertar_producto(&conn, "Original", 1000.0, 5);

        let respaldos = dir.path().join("respaldos");
        let nombre = crear_respaldo_conn(&conn, &respaldos, None, Some(10)).unwrap();
        assert!(nombre.starts_with("inventario-"));
        assert!(nombre.ends_with(".db.gz"));
        let archivo = respaldos.join(&nombre);
        assert!(archivo.is_file());

        // Modificar después del respaldo.
        conn.execute(
            "UPDATE productos SET stock = 99, nombre = 'Modificado' WHERE id = ?1",
            [p1],
        )
        .unwrap();

        let mut slot = Some(conn);
        let previo = restaurar_respaldo_conn(
            &mut slot,
            &db_path,
            &archivo,
            &respaldos,
            Some(10),
        )
        .unwrap();
        assert!(previo.contains("pre-restauracion"));
        assert!(respaldos.join(&previo).is_file());

        let conn = slot.as_ref().unwrap();
        let (nombre_restaurado, stock): (String, i64) = conn
            .query_row(
                "SELECT nombre, stock FROM productos WHERE id = ?1",
                [p1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(nombre_restaurado, "Original");
        assert_eq!(stock, 5);
        verificar_integridad(conn).unwrap();
    }

    #[test]
    fn restauracion_en_wal_activo_conserva_integridad() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("inventario.db");
        let mut slot = Some(abrir_conexion(&db_path).unwrap());
        {
            let conn = slot.as_mut().unwrap();
            conn.execute_batch("PRAGMA wal_autocheckpoint = 0;").unwrap();
            migrar(conn).unwrap();
        }
        let p1 = insertar_producto(slot.as_ref().unwrap(), "Original", 1000.0, 5);

        let respaldos = dir.path().join("respaldos");
        let nombre = crear_respaldo_conn(
            slot.as_ref().unwrap(),
            &respaldos,
            None,
            Some(10),
        )
        .unwrap();
        let archivo = respaldos.join(&nombre);

        {
            let conn = slot.as_ref().unwrap();
            conn.execute(
                "UPDATE productos SET stock = 99, nombre = 'Modificado' WHERE id = ?1",
                [p1],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO movimientos_inventario (producto_id, tipo, cantidad, motivo)
                 VALUES (?1, 'salida', 1, 'Prueba WAL')",
                [p1],
            )
            .unwrap();
        }
        let wal = ruta_journal(&db_path, "-wal");
        assert!(wal.exists(), "el WAL debe estar activo antes de restaurar");
        assert!(
            fs::metadata(&wal).unwrap().len() > 0,
            "el WAL debe contener páginas antes de restaurar"
        );

        let previo = restaurar_respaldo_conn(
            &mut slot,
            &db_path,
            &archivo,
            &respaldos,
            Some(10),
        )
        .unwrap();
        assert!(previo.contains("pre-restauracion"));
        assert!(respaldos.join(&previo).is_file());
        assert!(slot.is_some(), "la conexión debe quedar reabierta");

        let conn = slot.as_ref().unwrap();
        verificar_integridad(conn).unwrap();
        let (nombre_restaurado, stock): (String, i64) = conn
            .query_row(
                "SELECT nombre, stock FROM productos WHERE id = ?1",
                [p1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(nombre_restaurado, "Original");
        assert_eq!(stock, 5);
        let movimientos: i64 = conn
            .query_row("SELECT COUNT(*) FROM movimientos_inventario", [], |r| r.get(0))
            .unwrap();
        assert_eq!(movimientos, 0);

        let journal: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert!(journal.eq_ignore_ascii_case("wal"));
        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
    }

    #[test]
    fn actualizar_venta_rechaza_cambio_de_producto_en_linea() {
        let mut conn = conexion_prueba();
        let p1 = insertar_producto(&conn, "Original", 1000.0, 10);
        let p2 = insertar_producto(&conn, "Otro", 2000.0, 10);

        let tx = conn.transaction().unwrap();
        let venta_id = registrar_venta_tx(&tx, &venta_input(vec![(p1, 2)], 0.0)).unwrap();
        tx.commit().unwrap();
        let detalle_id: i64 = conn
            .query_row(
                "SELECT id FROM venta_detalles WHERE venta_id = ?1",
                [venta_id],
                |r| r.get(0),
            )
            .unwrap();

        for cantidad_nueva in [1_i64, 0_i64] {
            let tx = conn.transaction().unwrap();
            let err = actualizar_venta_tx(
                &tx,
                &VentaActualizarInput {
                    venta_id,
                    cliente_id: None,
                    descuento: 0.0,
                    items: vec![ItemActualizarInput {
                        id: detalle_id,
                        producto_id: p2,
                        cantidad_nueva,
                        cantidad_anterior: 2,
                        precio_unitario: 0.0,
                    }],
                },
            )
            .unwrap_err();
            assert_eq!(
                err,
                format!(
                    "DETALLE_INVALIDO: No se puede cambiar el producto de la línea ID {detalle_id}."
                )
            );
            drop(tx); // rollback

            let (total, descuento): (f64, f64) = conn
                .query_row(
                    "SELECT total, descuento FROM ventas WHERE id = ?1",
                    [venta_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((total, descuento), (2000.0, 0.0));
            let (producto_id, cantidad): (i64, i64) = conn
                .query_row(
                    "SELECT producto_id, cantidad FROM venta_detalles WHERE id = ?1",
                    [detalle_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((producto_id, cantidad), (p1, 2));
            let stocks: Vec<i64> = conn
                .prepare("SELECT stock FROM productos ORDER BY id")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert_eq!(stocks, vec![8, 10]);
            let movimientos: i64 = conn
                .query_row("SELECT COUNT(*) FROM movimientos_inventario", [], |r| r.get(0))
                .unwrap();
            assert_eq!(movimientos, 1);
        }
    }

    fn fila_importacion(clave: &str) -> FilaImportacionInput {
        FilaImportacionInput {
            clave: clave.to_string(),
            producto_id: None,
            nombre: "Producto Importado".to_string(),
            nombre_etiqueta: Some("IMPORTADO".to_string()),
            codigo_barras: None,
            categoria: Some("Prueba".to_string()),
            precio_compra: Some(1000.0),
            precio_venta: Some(2500.0),
            cantidad: Some(3),
        }
    }

    #[test]
    fn importar_fila_factura_crea_producto_con_rcn_y_movimiento() {
        let mut conn = conexion_prueba();
        let fila = fila_importacion("factura-nueva");
        let tx = conn.transaction().unwrap();
        let producto_id = importar_fila_factura_tx(&tx, &fila).unwrap();
        tx.commit().unwrap();

        let (codigo, nombre, stock): (String, String, i64) = conn
            .query_row(
                "SELECT codigo_barras, nombre, stock FROM productos WHERE id = ?1",
                [producto_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(nombre, "Producto Importado");
        assert_eq!(stock, 3);
        assert_eq!(codigo.len(), 8);
        assert!(codigo.starts_with("20"));
        assert!(codigo.chars().all(|c| c.is_ascii_digit()));
        let checksum = checksum_ean8(&codigo[..7]).unwrap();
        assert_eq!(&codigo[7..], checksum);

        let (estado, producto_importado): (String, Option<i64>) = conn
            .query_row(
                "SELECT estado, producto_id FROM importaciones_factura WHERE clave = ?1",
                ["factura-nueva"],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(estado, "completado");
        assert_eq!(producto_importado, Some(producto_id));

        let movimientos: Vec<(i64, String, i64)> = conn
            .prepare("SELECT producto_id, tipo, cantidad FROM movimientos_inventario")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(movimientos, vec![(producto_id, "entrada".to_string(), 3)]);
    }

    #[test]
    fn importar_fila_factura_con_producto_existente_solo_suma_stock() {
        let mut conn = conexion_prueba();
        let p1 = insertar_producto(&conn, "Existente", 5000.0, 10);
        let mut fila = fila_importacion("factura-existente");
        fila.producto_id = Some(p1);
        fila.cantidad = Some(2);

        let tx = conn.transaction().unwrap();
        let producto_id = importar_fila_factura_tx(&tx, &fila).unwrap();
        tx.commit().unwrap();
        assert_eq!(producto_id, p1);

        let productos: i64 = conn
            .query_row("SELECT COUNT(*) FROM productos", [], |r| r.get(0))
            .unwrap();
        assert_eq!(productos, 1);
        let stock: i64 = conn
            .query_row("SELECT stock FROM productos WHERE id = ?1", [p1], |r| r.get(0))
            .unwrap();
        assert_eq!(stock, 12);
        let movimientos: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM movimientos_inventario WHERE producto_id = ?1 AND tipo = 'entrada' AND cantidad = 2",
                [p1],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(movimientos, 1);
        let (estado, producto_importado): (String, Option<i64>) = conn
            .query_row(
                "SELECT estado, producto_id FROM importaciones_factura WHERE clave = ?1",
                ["factura-existente"],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(estado, "completado");
        assert_eq!(producto_importado, Some(p1));
    }

    #[test]
    fn importar_fila_factura_es_idempotente() {
        let mut conn = conexion_prueba();
        let fila = fila_importacion("factura-idempotente");

        let tx = conn.transaction().unwrap();
        let primero = importar_fila_factura_tx(&tx, &fila).unwrap();
        tx.commit().unwrap();

        let tx = conn.transaction().unwrap();
        let segundo = importar_fila_factura_tx(&tx, &fila).unwrap();
        tx.commit().unwrap();
        assert_eq!(primero, segundo);

        let productos: i64 = conn
            .query_row("SELECT COUNT(*) FROM productos", [], |r| r.get(0))
            .unwrap();
        let movimientos: i64 = conn
            .query_row("SELECT COUNT(*) FROM movimientos_inventario", [], |r| r.get(0))
            .unwrap();
        let stock: i64 = conn
            .query_row("SELECT stock FROM productos WHERE id = ?1", [primero], |r| r.get(0))
            .unwrap();
        let importaciones: i64 = conn
            .query_row("SELECT COUNT(*) FROM importaciones_factura", [], |r| r.get(0))
            .unwrap();
        assert_eq!((productos, movimientos, stock, importaciones), (1, 1, 3, 1));
    }

    #[test]
    fn importar_fila_factura_rechaza_estado_procesando() {
        let mut conn = conexion_prueba();
        conn.execute(
            "INSERT INTO importaciones_factura (clave, estado, nombre, cantidad)
             VALUES (?1, 'procesando', 'En curso', 1)",
            ["factura-procesando"],
        )
        .unwrap();

        let fila = fila_importacion("factura-procesando");
        let tx = conn.transaction().unwrap();
        let err = importar_fila_factura_tx(&tx, &fila).unwrap_err();
        assert!(err.starts_with("IMPORTACION_INCIERTA:"));
        drop(tx);

        let productos: i64 = conn
            .query_row("SELECT COUNT(*) FROM productos", [], |r| r.get(0))
            .unwrap();
        let movimientos: i64 = conn
            .query_row("SELECT COUNT(*) FROM movimientos_inventario", [], |r| r.get(0))
            .unwrap();
        assert_eq!((productos, movimientos), (0, 0));
        let estado: String = conn
            .query_row(
                "SELECT estado FROM importaciones_factura WHERE clave = ?1",
                ["factura-procesando"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(estado, "procesando");
    }

    #[test]
    fn importar_fila_factura_hace_rollback_si_falla_a_mitad() {
        let mut conn = conexion_prueba();
        let p1 = insertar_producto(&conn, "Existente", 5000.0, 5);
        conn.execute_batch(
            "CREATE TRIGGER fallo_movimiento BEFORE INSERT ON movimientos_inventario
             BEGIN SELECT RAISE(ABORT, 'fallo simulado importacion'); END;",
        )
        .unwrap();

        // Producto nuevo: falla al registrar el movimiento tras insertar producto.
        let fila_nueva = fila_importacion("factura-rollback-nueva");
        let tx = conn.transaction().unwrap();
        let err = importar_fila_factura_tx(&tx, &fila_nueva).unwrap_err();
        assert!(err.contains("fallo simulado importacion"));
        drop(tx);

        let (productos, importaciones, movimientos): (i64, i64, i64) = (
            conn.query_row("SELECT COUNT(*) FROM productos", [], |r| r.get(0))
                .unwrap(),
            conn.query_row("SELECT COUNT(*) FROM importaciones_factura", [], |r| r.get(0))
                .unwrap(),
            conn.query_row("SELECT COUNT(*) FROM movimientos_inventario", [], |r| r.get(0))
                .unwrap(),
        );
        assert_eq!((productos, importaciones, movimientos), (1, 0, 0));

        // Producto existente: falla tras actualizar stock; el stock debe revertirse.
        let mut fila_existente = fila_importacion("factura-rollback-existente");
        fila_existente.producto_id = Some(p1);
        fila_existente.cantidad = Some(2);
        let tx = conn.transaction().unwrap();
        let err = importar_fila_factura_tx(&tx, &fila_existente).unwrap_err();
        assert!(err.contains("fallo simulado importacion"));
        drop(tx);

        let stock: i64 = conn
            .query_row("SELECT stock FROM productos WHERE id = ?1", [p1], |r| r.get(0))
            .unwrap();
        assert_eq!(stock, 5);
        let importaciones: i64 = conn
            .query_row("SELECT COUNT(*) FROM importaciones_factura", [], |r| r.get(0))
            .unwrap();
        assert_eq!(importaciones, 0);
        let movimientos: i64 = conn
            .query_row("SELECT COUNT(*) FROM movimientos_inventario", [], |r| r.get(0))
            .unwrap();
        assert_eq!(movimientos, 0);
    }
}
