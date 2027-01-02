# Respaldo y restauración de la base de datos

## Qué se respalda

MAGAJI usa una base SQLite local (`inventario.db`). Los respaldos son snapshots
consistentes creados con `VACUUM INTO`, validados con `PRAGMA integrity_check`
y comprimidos en gzip con el nombre:

```text
inventario-AAAA-MM-DDTHH-MM-SS.db.gz
```

También se aceptan respaldos antiguos sin comprimir (`.db`). Si ya existe un
archivo con la misma marca de tiempo se agrega un sufijo numérico (`-2`, `-3`, ...).

La carpeta por defecto es `respaldos` dentro del directorio de configuración de
la aplicación. En **Configuración → Respaldos** se puede elegir otra carpeta,
por ejemplo una sincronizada con Google Drive o OneDrive. La aplicación no sube
archivos a la nube por sí sola.

## Respaldos automáticos y rotación

- El respaldo automático está activo por defecto cada 24 horas, con retención
  de 10 copias (configurable).
- Cada respaldo manual o automático rota la carpeta y elimina los archivos más
  antiguos que superen el límite configurado.
- La rotación considera archivos `.db.gz`, `.db` y copias previas a restauración
  (`inventario-<fecha>-pre-restauracion.db.gz`).

## Crear un respaldo manual

1. Abrir **Configuración → Respaldos**.
2. Verificar la carpeta de destino (o elegir una).
3. Pulsar **Crear respaldo ahora**.
4. Confirmar que el archivo aparece en la lista de respaldos existentes.

## Restaurar un respaldo

1. Abrir **Configuración → Respaldos**.
2. Localizar el respaldo deseado en la lista y pulsar **Restaurar**.
3. Confirmar la advertencia.
4. La aplicación:
   - descomprime y valida el respaldo con `integrity_check`;
   - crea automáticamente un respaldo preventivo del estado actual con el
     sufijo `-pre-restauracion`;
   - restaura la base usando la API de backup de SQLite;
   - recarga la interfaz para mostrar los datos restaurados.
5. Anotar o guardar el nombre del respaldo preventivo mostrado en el mensaje.

Si el respaldo está dañado o no es una base SQLite válida, la restauración se
cancela sin modificar la base activa.

## Procedimiento de emergencia (fuera de la aplicación)

Use este procedimiento solo si la aplicación no arranca:

1. Cerrar completamente MAGAJI.
2. Copiar la base actual (`inventario.db`) a una carpeta segura como evidencia.
3. Copiar el respaldo elegido y descomprimirlo si termina en `.db.gz`.
4. Reemplazar `inventario.db` por el archivo descomprimido en el directorio de
   datos de la aplicación.
5. Abrir MAGAJI y verificar ventas, productos y movimientos recientes.

## Verificación recomendada

- Confirmar que el archivo de respaldo aparece con tamaño mayor que cero.
- Probar una restauración en un equipo o copia de prueba antes de usarla en
  producción.
- Conservar al menos un respaldo en una ubicación distinta al disco principal.
