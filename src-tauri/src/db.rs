//! Acceso transaccional a la base de datos SQLite local.
//!
//! `tauri-plugin-sql` usa un pool de conexiones: cada `execute`/`select` desde
//! JS puede tomar una conexión distinta, por lo que `BEGIN`/`COMMIT` repartidos
//! en varias llamadas no garantizan atomicidad. Las escrituras multi-sentencia
//! de ventas se ejecutan aquí sobre una única conexión `rusqlite` protegida por
//! un `Mutex`, usando `Connection::transaction()`.

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager, State};

pub struct DbState(pub Mutex<Connection>);

/// Campos de cada línea de venta que envía el frontend.
#[derive(serde::Deserialize)]
pub struct ItemVentaInput {
    pub producto_id: i64,
    pub cantidad: i64,
    pub precio_unitario: f64,
    pub subtotal: f64,
}

/// Datos de una venta nueva.
#[derive(serde::Deserialize)]
pub struct VentaInput {
    pub total: f64,
    pub descuento: f64,
    pub cliente_id: Option<i64>,
    pub items: Vec<ItemVentaInput>,
}

/// Campos de cada línea al editar una venta existente.
#[derive(serde::Deserialize)]
pub struct ItemActualizarInput {
    #[serde(default)]
    pub id: i64,
    pub producto_id: i64,
    pub cantidad_nueva: i64,
    pub cantidad_anterior: i64,
    pub precio_unitario: f64,
}

/// Datos para actualizar cliente, descuento y líneas de una venta.
#[derive(serde::Deserialize)]
pub struct VentaActualizarInput {
    pub venta_id: i64,
    pub cliente_id: Option<i64>,
    pub descuento: f64,
    pub items: Vec<ItemActualizarInput>,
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
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("DB_ERROR: No se pudo crear el directorio de datos '{}': {e}", dir.display()))?;

    let db_path = dir.join("inventario.db");
    let conn = Connection::open(&db_path)
        .map_err(|e| format!("DB_ERROR: No se pudo abrir '{}': {e}", db_path.display()))?;

    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("DB_ERROR: No se pudo configurar busy_timeout: {e}"))?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")
        .map_err(|e| format!("DB_ERROR: No se pudieron aplicar los PRAGMAs: {e}"))?;

    Ok(DbState(Mutex::new(conn)))
}

fn db_error(err: impl std::fmt::Display) -> String {
    format!("DB_ERROR: {err}")
}

fn obtener_producto(tx: &Transaction<'_>, id: i64) -> Result<Option<(i64, String)>, String> {
    let mut stmt = tx
        .prepare("SELECT stock, nombre FROM productos WHERE id = ?1")
        .map_err(db_error)?;
    stmt.query_row([id], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
        .optional()
        .map_err(db_error)
}

fn registrar_movimiento(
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

fn descontar_stock_edicion(
    tx: &Transaction<'_>,
    producto_id: i64,
    cantidad: i64,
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
        Some((stock, nombre)) => Err(format!(
            "STOCK_INSUFICIENTE: Stock insuficiente de \"{nombre}\": disponibles {stock}, faltan {cantidad} para el aumento."
        )),
        None => Err(format!(
            "PRODUCTO_NO_EXISTE: Un producto de la venta (ID {producto_id}) ya no existe en el catálogo."
        )),
    }
}

/// Registra cabecera, detalles, descuento de stock y movimientos de una venta
/// dentro de una única transacción SQLite.
#[tauri::command]
pub fn registrar_venta(venta: VentaInput, state: State<'_, DbState>) -> Result<i64, String> {
    if venta.items.is_empty() {
        return Err("CARRITO_VACIO: No hay productos en el carrito.".to_string());
    }
    if !venta.total.is_finite() || venta.total < 0.0 {
        return Err("TOTAL_INVALIDO: El total de la venta no es válido.".to_string());
    }

    // Un mismo producto puede venir en varias líneas: agrupamos para validar stock.
    let mut requerido: BTreeMap<i64, i64> = BTreeMap::new();
    for item in &venta.items {
        if item.producto_id <= 0 || item.cantidad <= 0 {
            return Err("ITEM_INVALIDO: Hay un producto con cantidad inválida en el carrito.".to_string());
        }
        if !item.precio_unitario.is_finite() || !item.subtotal.is_finite() {
            return Err("ITEM_INVALIDO: Hay un producto con precio o subtotal inválido en el carrito.".to_string());
        }
        *requerido.entry(item.producto_id).or_insert(0) += item.cantidad;
    }

    let mut conn = state
        .0
        .lock()
        .map_err(|_| "DB_ERROR: No se pudo obtener la conexión a la base de datos.".to_string())?;
    let tx = conn.transaction().map_err(db_error)?;

    for (producto_id, cant) in &requerido {
        match obtener_producto(&tx, *producto_id)? {
            None => {
                return Err(format!(
                    "PRODUCTO_NO_EXISTE: Un producto del carrito (ID {producto_id}) ya no existe en el catálogo."
                ));
            }
            Some((stock, nombre)) => {
                if stock < *cant {
                    return Err(format!(
                        "STOCK_INSUFICIENTE: Stock insuficiente de \"{nombre}\": disponibles {stock}, se intentan vender {cant}."
                    ));
                }
            }
        }
    }

    let descuento = if venta.descuento.is_finite() && venta.descuento > 0.0 {
        venta.descuento
    } else {
        0.0
    };

    tx.execute(
        "INSERT INTO ventas (total, descuento, cliente_id, fecha) VALUES (?1, ?2, ?3, datetime('now', 'localtime'))",
        params![venta.total, descuento, venta.cliente_id],
    )
    .map_err(db_error)?;
    let venta_id = tx.last_insert_rowid();

    for item in &venta.items {
        tx.execute(
            "INSERT INTO venta_detalles (venta_id, producto_id, cantidad, precio_unitario, subtotal) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                venta_id,
                item.producto_id,
                item.cantidad,
                item.precio_unitario,
                item.subtotal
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
            return match obtener_producto(&tx, item.producto_id)? {
                Some((stock, nombre)) => Err(format!(
                    "STOCK_INSUFICIENTE: Stock insuficiente de \"{nombre}\": disponibles {stock}, se intentan vender {}.",
                    item.cantidad
                )),
                None => Err(format!(
                    "PRODUCTO_NO_EXISTE: Un producto del carrito (ID {}) ya no existe en el catálogo.",
                    item.producto_id
                )),
            };
        }

        registrar_movimiento(
            &tx,
            item.producto_id,
            "salida",
            item.cantidad,
            &format!("Venta #{venta_id}"),
        )?;
    }

    tx.commit().map_err(db_error)?;
    Ok(venta_id)
}

/// Anula una venta: restaura stock, registra movimientos y elimina cabecera y
/// detalles, todo en una única transacción.
#[tauri::command]
pub fn anular_venta(venta_id: i64, state: State<'_, DbState>) -> Result<(), String> {
    let mut conn = state
        .0
        .lock()
        .map_err(|_| "DB_ERROR: No se pudo obtener la conexión a la base de datos.".to_string())?;
    let tx = conn.transaction().map_err(db_error)?;

    let existe: Option<i64> = tx
        .query_row("SELECT id FROM ventas WHERE id = ?1", [venta_id], |row| row.get(0))
        .optional()
        .map_err(db_error)?;
    if existe.is_none() {
        return Err("VENTA_NO_EXISTE: La venta indicada no existe.".to_string());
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

    for (producto_id, cantidad) in detalles {
        devolver_stock(&tx, producto_id, cantidad, "Un producto de la venta")?;
        registrar_movimiento(
            &tx,
            producto_id,
            "entrada",
            cantidad,
            &format!("Anulación venta #{venta_id}"),
        )?;
    }

    tx.execute("DELETE FROM venta_detalles WHERE venta_id = ?1", [venta_id])
        .map_err(db_error)?;
    tx.execute("DELETE FROM ventas WHERE id = ?1", [venta_id])
        .map_err(db_error)?;

    tx.commit().map_err(db_error)?;
    Ok(())
}

/// Actualiza cliente, descuento y líneas de una venta, ajustando stock y
/// registrando movimientos en una única transacción.
#[tauri::command]
pub fn actualizar_venta(venta: VentaActualizarInput, state: State<'_, DbState>) -> Result<(), String> {
    for item in &venta.items {
        if item.producto_id <= 0 || item.cantidad_nueva < 0 || item.cantidad_anterior < 0 {
            return Err("ITEM_INVALIDO: Hay un producto con cantidad inválida en la venta.".to_string());
        }
        if !item.precio_unitario.is_finite() {
            return Err("ITEM_INVALIDO: Hay un producto con precio inválido en la venta.".to_string());
        }
    }

    let mut conn = state
        .0
        .lock()
        .map_err(|_| "DB_ERROR: No se pudo obtener la conexión a la base de datos.".to_string())?;
    let tx = conn.transaction().map_err(db_error)?;

    let existe: Option<i64> = tx
        .query_row("SELECT id FROM ventas WHERE id = ?1", [venta.venta_id], |row| row.get(0))
        .optional()
        .map_err(db_error)?;
    if existe.is_none() {
        return Err("VENTA_NO_EXISTE: La venta indicada no existe.".to_string());
    }

    // Pre-validar incrementos contra el stock disponible, dentro de la transacción.
    for item in &venta.items {
        let extra = item.cantidad_nueva - item.cantidad_anterior;
        if item.cantidad_nueva > 0 && extra > 0 {
            match obtener_producto(&tx, item.producto_id)? {
                None => {
                    return Err(
                        "PRODUCTO_NO_EXISTE: Un producto de la venta ya no existe en el catálogo."
                            .to_string(),
                    );
                }
                Some((stock, nombre)) => {
                    if stock < extra {
                        return Err(format!(
                            "STOCK_INSUFICIENTE: Stock insuficiente de \"{nombre}\": disponibles {stock}, faltan {extra} para el aumento."
                        ));
                    }
                }
            }
        }
    }

    for item in &venta.items {
        let diff = item.cantidad_anterior - item.cantidad_nueva;
        let es_nuevo = item.id <= 0;

        if item.cantidad_nueva == 0 {
            if !es_nuevo {
                tx.execute("DELETE FROM venta_detalles WHERE id = ?1", [item.id])
                    .map_err(db_error)?;
                devolver_stock(&tx, item.producto_id, item.cantidad_anterior, "Un producto de la venta")?;
                registrar_movimiento(
                    &tx,
                    item.producto_id,
                    "entrada",
                    item.cantidad_anterior,
                    &format!("Edición venta #{} — item eliminado", venta.venta_id),
                )?;
            }
        } else {
            let nuevo_subtotal = item.cantidad_nueva as f64 * item.precio_unitario;
            if es_nuevo {
                tx.execute(
                    "INSERT INTO venta_detalles (venta_id, producto_id, cantidad, precio_unitario, subtotal) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        venta.venta_id,
                        item.producto_id,
                        item.cantidad_nueva,
                        item.precio_unitario,
                        nuevo_subtotal
                    ],
                )
                .map_err(db_error)?;
                descontar_stock_edicion(&tx, item.producto_id, item.cantidad_nueva)?;
                registrar_movimiento(
                    &tx,
                    item.producto_id,
                    "salida",
                    item.cantidad_nueva,
                    &format!("Edición venta #{} — producto agregado", venta.venta_id),
                )?;
            } else {
                tx.execute(
                    "UPDATE venta_detalles SET cantidad = ?1, subtotal = ?2 WHERE id = ?3",
                    params![item.cantidad_nueva, nuevo_subtotal, item.id],
                )
                .map_err(db_error)?;
                if diff > 0 {
                    devolver_stock(&tx, item.producto_id, diff, "Un producto de la venta")?;
                    registrar_movimiento(
                        &tx,
                        item.producto_id,
                        "entrada",
                        diff,
                        &format!("Edición venta #{}", venta.venta_id),
                    )?;
                } else if diff < 0 {
                    let cantidad = -diff;
                    descontar_stock_edicion(&tx, item.producto_id, cantidad)?;
                    registrar_movimiento(
                        &tx,
                        item.producto_id,
                        "salida",
                        cantidad,
                        &format!("Edición venta #{}", venta.venta_id),
                    )?;
                }
            }
        }
    }

    let subtotal: f64 = tx
        .query_row(
            "SELECT CAST(COALESCE(SUM(subtotal), 0) AS REAL) FROM venta_detalles WHERE venta_id = ?1",
            [venta.venta_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    let descuento = if venta.descuento.is_finite() {
        venta.descuento
    } else {
        0.0
    };
    let total = (subtotal - descuento).max(0.0);

    tx.execute(
        "UPDATE ventas SET cliente_id = ?1, descuento = ?2, total = ?3 WHERE id = ?4",
        params![venta.cliente_id, descuento, total, venta.venta_id],
    )
    .map_err(db_error)?;

    tx.commit().map_err(db_error)?;
    Ok(())
}
