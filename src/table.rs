// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright The LanceDB Authors

//! Complete Table API implementation for LanceDB C bindings
//!
//! This module provides all table operations using Arrow-only APIs,
//! combining both simple and full table functionality.

use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use arrow_array::{Array, LargeBinaryArray, RecordBatch, RecordBatchReader, StructArray};
use arrow_schema::{ArrowError, DataType, Field, Schema};
use futures::TryStreamExt;
use lance::dataset::transaction::UpdateMapEntry;
use lance::dataset::WriteMode;
use lancedb_sdk::blob::BlobRangeRequest;
use lancedb_sdk::datafusion::logical_expr::Expr;
use lancedb_sdk::query::{ExecutableQuery, QueryBase};
use lancedb_sdk::table::{
    AddDataMode, ColumnAlteration, FieldMetadataUpdate, NaNVectorBehavior, NewColumnTransform, Ref,
    WriteOptions,
};

use crate::connection::{c_string_array, free_c_string_array, LanceDBTable};
use crate::error::{
    clear_error_message, handle_error, set_custom_error_message, set_invalid_argument_message,
    set_not_supported_message, set_unknown_error_message, LanceDBError,
};
use crate::expr::LanceDBExpr;
use crate::ipc::{self, LanceDBIpcBuffer};
use crate::runtime::run_blocking;
use crate::types::{
    bool_from_c_int, write_options_from_c, LanceDBMergeInsertConfig, LanceDBMergeInsertOptions,
    LanceDBMergeInsertResult, LanceDBMergeInsertResultV2, LanceDBRecordBatchReader,
    LanceDBWriteOptions,
};

/// Get table schema as Arrow C ABI
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `schema_out` must be a valid pointer to receive the Arrow schema
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
/// - The caller is responsible for releasing the schema using Arrow C ABI
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_arrow_schema(
    table: *const LanceDBTable,
    schema_out: *mut *mut arrow_schema::ffi::FFI_ArrowSchema,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || schema_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.schema().await }) {
        Ok(schema) => {
            // Convert to Arrow C ABI. The C data interface cannot represent every
            // Arrow schema, so report a conversion failure instead of panicking.
            let ffi_schema = match arrow_schema::ffi::FFI_ArrowSchema::try_from(&*schema) {
                Ok(schema) => Box::new(schema),
                Err(error) => {
                    set_custom_error_message(
                        error_message,
                        &format!("Failed to convert Arrow schema to C ABI: {error}"),
                    );
                    return LanceDBError::Arrow;
                }
            };
            *schema_out = Box::into_raw(ffi_schema);
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Write the table schema as an Arrow IPC file that holds no batch
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
///   or `lancedb_table_create`; it is only borrowed
/// - `buffer_out` must be a valid pointer to receive the file bytes
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - `LANCEDB_SUCCESS` with `*buffer_out` holding a readable IPC file that carries
///   the full table schema and no record batch
/// - The SDK error code and text when the schema cannot be read, or
///   `LANCEDB_ARROW` when the schema cannot be encoded
///
/// On entry, `*buffer_out` and `*error_message` are cleared. Free the bytes with
/// `lancedb_ipc_buffer_free()` and a returned error message with
/// `lancedb_free_string()`.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_schema_ipc_file(
    table: *const LanceDBTable,
    buffer_out: *mut LanceDBIpcBuffer,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if !buffer_out.is_null() {
        *buffer_out = LanceDBIpcBuffer::EMPTY;
    }
    clear_error_message(error_message);

    if table.is_null() || buffer_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();
    match run_blocking(async move { tbl.schema().await }) {
        Ok(schema) => match ipc::write_ipc_file_from_schema(&schema) {
            Ok(bytes) => {
                *buffer_out = LanceDBIpcBuffer::from_file_bytes(bytes);
                LanceDBError::Success
            }
            Err(error) => handle_error(
                &lancedb_sdk::error::Error::Arrow { source: error },
                error_message,
            ),
        },
        Err(error) => handle_error(&error, error_message),
    }
}

/// One borrowed request for `lancedb_table_fetch_blob_ranges`.
///
/// The request names a row id and a byte range inside that row's blob value.
/// Requests may be repeated or reordered; the result follows this array's order.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct LanceDBBlobRangeRequest {
    /// Row id of the blob value to read.
    pub row_id: u64,
    /// Byte offset from the beginning of the blob value.
    pub offset: u64,
    /// Number of bytes to read.
    pub length: u64,
}

/// Validate a borrowed C array before forming a Rust slice.
fn c_array_len_is_valid<T>(count: usize) -> bool {
    count
        .checked_mul(std::mem::size_of::<T>())
        .is_some_and(|bytes| bytes <= isize::MAX as usize)
}

/// Borrow a caller-owned C array for the duration of one FFI call.
///
/// A zero count accepts a NULL pointer and yields an empty slice. A positive
/// count requires a non-NULL pointer whose byte length is representable as a
/// Rust slice.
pub(crate) unsafe fn borrowed_slice<'a, T>(
    ptr: *const T,
    count: usize,
    error_message: *mut *mut c_char,
) -> Option<&'a [T]> {
    if count == 0 {
        return Some(&[]);
    }
    if ptr.is_null() || !c_array_len_is_valid::<T>(count) {
        set_invalid_argument_message(error_message);
        return None;
    }
    Some(std::slice::from_raw_parts(ptr, count))
}

/// Hand a materialized blob array and its schema to the caller as Arrow C Data.
unsafe fn publish_blob_array(
    array: LargeBinaryArray,
    column: &str,
    array_out: *mut *mut arrow_array::ffi::FFI_ArrowArray,
    schema_out: *mut *mut arrow_schema::ffi::FFI_ArrowSchema,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    let field = Field::new(column, DataType::LargeBinary, true);
    let schema = match arrow_schema::ffi::FFI_ArrowSchema::try_from(&field) {
        Ok(schema) => schema,
        Err(error) => {
            return handle_error(
                &lancedb_sdk::error::Error::Arrow { source: error },
                error_message,
            )
        }
    };

    let ffi_array = arrow_array::ffi::FFI_ArrowArray::new(&array.into_data());
    *array_out = Box::into_raw(Box::new(ffi_array));
    *schema_out = Box::into_raw(Box::new(schema));
    LanceDBError::Success
}

/// List row-addressable Blob v1 and v2 columns in declaration order.
///
/// Struct-nested blobs use dotted paths. Blobs inside lists are omitted because
/// a row id cannot identify an individual list element. An empty table list
/// succeeds with a NULL array and a zero count.
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `columns_out` must be a valid pointer to receive the string array
/// - `count_out` must be a valid pointer to receive the string count
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
/// - The caller frees the strings and array with `lancedb_free_blob_columns`
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_blob_columns(
    table: *const LanceDBTable,
    columns_out: *mut *mut *mut c_char,
    count_out: *mut usize,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if !columns_out.is_null() {
        *columns_out = ptr::null_mut();
    }
    if !count_out.is_null() {
        *count_out = 0;
    }
    clear_error_message(error_message);

    if table.is_null() || columns_out.is_null() || count_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();
    match run_blocking(async move { tbl.blob_columns().await }) {
        Ok(columns) => {
            let count = columns.len();
            match c_string_array(columns) {
                Some(columns) => {
                    *columns_out = columns;
                    *count_out = count;
                    LanceDBError::Success
                }
                None => {
                    set_unknown_error_message(error_message);
                    LanceDBError::Unknown
                }
            }
        }
        Err(error) => handle_error(&error, error_message),
    }
}

/// Free the blob column-name array returned by `lancedb_table_blob_columns`.
///
/// # Safety
/// - `columns` must be a pointer returned by `lancedb_table_blob_columns`
/// - `count` must match the count returned by that call
#[no_mangle]
pub unsafe extern "C" fn lancedb_free_blob_columns(columns: *mut *mut c_char, count: usize) {
    free_c_string_array(columns, count);
}

/// Materialize blob bytes for borrowed row ids.
///
/// The result is one Arrow C Data `LargeBinary` array whose values match
/// `row_ids` in length, order and duplicates. NULL blobs stay NULL and valid
/// empty blobs are empty byte strings. An empty input succeeds without reading
/// blob bytes and yields an empty array. One missing or deleted row id rejects
/// the whole request without partial results.
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `column` must be a valid NUL-terminated UTF-8 string
/// - `row_ids` is borrowed for this call; it may be NULL only when `num_row_ids` is 0
/// - `array_out` must be a valid pointer to receive the Arrow C Data array
/// - `schema_out` must be a valid pointer to receive its Arrow C Data schema
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
/// - The caller frees the array with `lancedb_free_arrow_array` and the schema
///   with `lancedb_free_arrow_schema`. Both results own their storage and stay
///   valid independently of the table and of each other.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_fetch_blobs(
    table: *const LanceDBTable,
    column: *const c_char,
    row_ids: *const u64,
    num_row_ids: usize,
    array_out: *mut *mut arrow_array::ffi::FFI_ArrowArray,
    schema_out: *mut *mut arrow_schema::ffi::FFI_ArrowSchema,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if !array_out.is_null() {
        *array_out = ptr::null_mut();
    }
    if !schema_out.is_null() {
        *schema_out = ptr::null_mut();
    }
    clear_error_message(error_message);

    if table.is_null() || array_out.is_null() || schema_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }
    let Some(column) = required_c_string(column, error_message) else {
        return LanceDBError::InvalidArgument;
    };
    let Some(row_ids) = borrowed_slice(row_ids, num_row_ids, error_message) else {
        return LanceDBError::InvalidArgument;
    };

    let tbl = (*table).inner.clone();
    let column_name = column.to_string();
    let row_ids = row_ids.to_vec();
    match run_blocking(async move { tbl.fetch_blobs(column_name, &row_ids).await }) {
        Ok(array) => publish_blob_array(array, column, array_out, schema_out, error_message),
        Err(error) => handle_error(&error, error_message),
    }
}

/// Materialize borrowed blob-local byte ranges.
///
/// The result is one Arrow C Data `LargeBinary` array that follows the request
/// order exactly, including duplicate and reordered requests. NULL blobs stay
/// NULL, empty ranges on non-NULL blobs are empty byte strings, and an empty
/// request list succeeds without reading blob bytes. One missing row id or
/// invalid range rejects the whole request without partial results.
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `column` must be a valid NUL-terminated UTF-8 string
/// - `requests` is borrowed for this call; it may be NULL only when `num_requests` is 0
/// - `array_out` must be a valid pointer to receive the Arrow C Data array
/// - `schema_out` must be a valid pointer to receive its Arrow C Data schema
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
/// - The caller frees the array with `lancedb_free_arrow_array` and the schema
///   with `lancedb_free_arrow_schema`. Both results own their storage and stay
///   valid independently of the table and of each other.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_fetch_blob_ranges(
    table: *const LanceDBTable,
    column: *const c_char,
    requests: *const LanceDBBlobRangeRequest,
    num_requests: usize,
    array_out: *mut *mut arrow_array::ffi::FFI_ArrowArray,
    schema_out: *mut *mut arrow_schema::ffi::FFI_ArrowSchema,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if !array_out.is_null() {
        *array_out = ptr::null_mut();
    }
    if !schema_out.is_null() {
        *schema_out = ptr::null_mut();
    }
    clear_error_message(error_message);

    if table.is_null() || array_out.is_null() || schema_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }
    let Some(column) = required_c_string(column, error_message) else {
        return LanceDBError::InvalidArgument;
    };
    let Some(requests) = borrowed_slice(requests, num_requests, error_message) else {
        return LanceDBError::InvalidArgument;
    };

    let tbl = (*table).inner.clone();
    let column_name = column.to_string();
    let requests: Vec<BlobRangeRequest> = requests
        .iter()
        .map(|request| BlobRangeRequest::new(request.row_id, request.offset, request.length))
        .collect();
    match run_blocking(async move { tbl.fetch_blob_ranges(column_name, requests).await }) {
        Ok(array) => publish_blob_array(array, column, array_out, schema_out, error_message),
        Err(error) => handle_error(&error, error_message),
    }
}

/// Add-data modes for `lancedb_table_add_with_options`
///
/// Append keeps existing rows. Overwrite replaces them with the supplied data.
/// These values are part of the public header.
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LanceDBAddDataMode {
    /// Keep the existing rows and append the new data
    Append = 0,
    /// Replace the table contents with the new data
    Overwrite = 1,
}

/// How an add treats NaN and null elements in vector columns
///
/// Error is the SDK default. Keep stores such vectors, but they are not indexed
/// for search. Whole null vectors are allowed by both modes.
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LanceDBNaNVectorBehavior {
    /// Reject vectors that contain NaN values or null elements
    Error = 0,
    /// Store the vectors without indexing them for search
    Keep = 1,
}

/// Fields of `LanceDBAddOptions` that carry an override
///
/// These values are part of the public header.
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LanceDBAddOptionsField {
    /// Use `retries`
    Retries = 1 << 0,
    /// Use `write_parallelism`
    WriteParallelism = 1 << 1,
}

const ADD_RETRIES: u32 = LanceDBAddOptionsField::Retries as u32;
const ADD_WRITE_PARALLELISM: u32 = LanceDBAddOptionsField::WriteParallelism as u32;
const ADD_ALL_FIELDS: u32 = ADD_RETRIES | ADD_WRITE_PARALLELISM;

/// Options for `lancedb_table_add_with_options`
///
/// A zero-initialized struct uses the default Append mode, the default Error
/// NaN handling, no Lance write parameters, no retry or write-parallelism
/// override, and the external-blob switch disabled. `set_fields` only controls
/// `retries` and `write_parallelism`; the other fields are read from every
/// non-NULL options pointer.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct LanceDBAddOptions {
    /// Bitmask of `LanceDBAddOptionsField` values; 0 leaves retries and
    /// write_parallelism unset
    pub set_fields: u32,
    /// One of the `LanceDBAddDataMode` values
    pub mode: c_int,
    /// Per-call Lance write options (NULL for the SDK defaults)
    pub write_options: *const LanceDBWriteOptions,
    /// Per-call remote failed-attempt threshold when its bit is set
    pub retries: u8,
    /// One of the `LanceDBNaNVectorBehavior` values
    pub on_nan_vectors: c_int,
    /// Number of parallel write streams when its bit is set. Enterprise servers
    /// older than 0.4.0 always use the single-request add path, and empty input
    /// takes that path even on multipart-capable servers. An explicit zero is
    /// rejected by the SDK as invalid input before backend dispatch.
    pub write_parallelism: usize,
    /// Allow blob URIs outside registered bases (1 = true, 0 = false)
    pub allow_external_blob_outside_bases: c_int,
}

/// Result of an add operation
///
/// `version` is copied unchanged from the SDK's `AddResult`. A value of zero
/// means a legacy remote server did not return a commit version.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LanceDBAddResult {
    /// Commit version reported by the SDK; 0 may mean the server did not report one
    pub version: u64,
}

/// The parts of an add request that do not depend on C argument layout
struct AddSettings {
    mode: AddDataMode,
    write_options: WriteOptions,
    retries: Option<u8>,
    on_nan_vectors: NaNVectorBehavior,
    write_parallelism: Option<usize>,
    allow_external_blob_outside_bases: bool,
}

/// Parse `LanceDBAddOptions` and align the write parameters with the public mode
///
/// The embedded SDK uses `WriteParams::mode` directly when write parameters are
/// supplied, and that mode defaults to Create. The binding therefore writes the
/// same effective mode into both the add builder and any supplied parameters so
/// that a C caller only has to choose one mode.
unsafe fn add_settings_from_c(options: *const LanceDBAddOptions) -> Result<AddSettings, String> {
    let mut settings = AddSettings {
        mode: AddDataMode::Append,
        write_options: WriteOptions::default(),
        retries: None,
        on_nan_vectors: NaNVectorBehavior::Error,
        write_parallelism: None,
        allow_external_blob_outside_bases: false,
    };

    if options.is_null() {
        return Ok(settings);
    }

    let options = &*options;
    let unknown = options.set_fields & !ADD_ALL_FIELDS;
    if unknown != 0 {
        return Err(format!("unknown add option bits: 0x{unknown:x}"));
    }

    settings.mode = match options.mode {
        // LANCEDB_ADD_DATA_MODE_APPEND
        0 => AddDataMode::Append,
        // LANCEDB_ADD_DATA_MODE_OVERWRITE
        1 => AddDataMode::Overwrite,
        other => {
            return Err(format!(
                "'mode' value {other} is not a LanceDBAddDataMode enumerator"
            ))
        }
    };

    settings.write_options = write_options_from_c(options.write_options)?;
    if let Some(params) = settings.write_options.lance_write_params.as_mut() {
        params.mode = match &settings.mode {
            AddDataMode::Append => WriteMode::Append,
            AddDataMode::Overwrite => WriteMode::Overwrite,
        };
    }

    settings.on_nan_vectors = match options.on_nan_vectors {
        // LANCEDB_NAN_VECTOR_BEHAVIOR_ERROR
        0 => NaNVectorBehavior::Error,
        // LANCEDB_NAN_VECTOR_BEHAVIOR_KEEP
        1 => NaNVectorBehavior::Keep,
        other => {
            return Err(format!(
                "'on_nan_vectors' value {other} is not a LanceDBNaNVectorBehavior enumerator"
            ))
        }
    };

    if options.set_fields & ADD_RETRIES != 0 {
        settings.retries = Some(options.retries);
    }
    if options.set_fields & ADD_WRITE_PARALLELISM != 0 {
        settings.write_parallelism = Some(options.write_parallelism);
    }
    settings.allow_external_blob_outside_bases = bool_from_c_int(
        "allow_external_blob_outside_bases",
        options.allow_external_blob_outside_bases,
    )?;

    Ok(settings)
}

/// Run one SDK add with an already-owned reader
unsafe fn execute_add(
    table: *const LanceDBTable,
    reader: Box<dyn RecordBatchReader + Send>,
    options: *const LanceDBAddOptions,
    result_out: *mut LanceDBAddResult,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let settings = match add_settings_from_c(options) {
        Ok(settings) => settings,
        Err(message) => {
            set_custom_error_message(error_message, &message);
            return LanceDBError::InvalidArgument;
        }
    };

    let AddSettings {
        mode,
        write_options,
        retries,
        on_nan_vectors,
        write_parallelism,
        allow_external_blob_outside_bases,
    } = settings;

    let tbl = (*table).inner.clone();

    let mut builder = tbl
        .add(reader)
        .mode(mode)
        .write_options(write_options)
        .on_nan_vectors(on_nan_vectors)
        .allow_external_blob_outside_bases(allow_external_blob_outside_bases);
    if let Some(retries) = retries {
        // An explicit 0 reaches the SDK as a disabled retry budget; an omitted
        // retry leaves the SDK default in place. Embedded tables ignore it.
        builder = builder.retries(retries);
    }
    if let Some(write_parallelism) = write_parallelism {
        // An explicit 0 is passed through so the SDK rejects it at execute time.
        builder = builder.write_parallelism(write_parallelism);
    }

    match run_blocking(builder.execute()) {
        Ok(add_result) => {
            if !result_out.is_null() {
                *result_out = LanceDBAddResult {
                    version: add_result.version,
                };
            }
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Add data to table using Arrow RecordBatchReader
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `reader` must be a valid pointer to LanceDBRecordBatchReader
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_add(
    table: *const LanceDBTable,
    reader: *mut LanceDBRecordBatchReader,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || reader.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    // The legacy entry point keeps its ownership contract: a NULL table or
    // reader returns before the reader is taken.
    let reader_box = Box::from_raw(reader);
    execute_add(
        table,
        reader_box.into_inner(),
        ptr::null(),
        ptr::null_mut(),
        error_message,
    )
}

/// Add data to table with write options and an optional SDK commit result
///
/// The reader is owned from the moment this function is called. A non-NULL
/// reader is consumed before the table and options are validated, so every
/// rejection after that point frees it exactly once.
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `reader` must be a non-NULL pointer to a LanceDBRecordBatchReader; it is
///   consumed by this function on every path after the NULL check
/// - `options`, when not NULL, must be a readable `LanceDBAddOptions`; its
///   `write_options` pointer, when not NULL, must be readable for the call
/// - `result_out` can be NULL when the caller does not need the SDK result
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - `LANCEDB_SUCCESS` after the commit
/// - `LANCEDB_INVALID_ARGUMENT` for a NULL reader, table, or unrecognized option
/// - The SDK error code for a rejected add
///
/// A non-NULL `result_out` is written only after a successful commit and is
/// left unchanged on failure. Free a returned error message with
/// `lancedb_free_string()`.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_add_with_options(
    table: *const LanceDBTable,
    reader: *mut LanceDBRecordBatchReader,
    options: *const LanceDBAddOptions,
    result_out: *mut LanceDBAddResult,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if reader.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let reader_box = Box::from_raw(reader);
    execute_add(
        table,
        reader_box.into_inner(),
        options,
        result_out,
        error_message,
    )
}

/// One way the SDK can restrict which matched rows a merge updates
///
/// The condition is owned, so that it can move to the runtime's worker threads.
enum MergeUpdateCondition {
    Sql(String),
    Expr(Expr),
}

/// The parts of a merge insert request that do not depend on C argument layout
struct MergeInsertSettings {
    when_matched_update_all: bool,
    update_condition: Option<MergeUpdateCondition>,
    when_not_matched_insert_all: bool,
    when_not_matched_by_source_delete: bool,
    when_not_matched_by_source_delete_filter: Option<String>,
    when_not_matched_by_source_delete_expr: Option<Expr>,
    timeout: Option<Duration>,
    use_index: Option<bool>,
    retries: Option<u8>,
}

/// Read the join columns, rejecting a missing array or an empty or non-UTF-8 name
unsafe fn parse_on_columns(
    on_columns: *const *const c_char,
    num_columns: usize,
) -> Option<Vec<String>> {
    if on_columns.is_null() || num_columns == 0 {
        return None;
    }

    let mut column_names = Vec::with_capacity(num_columns);
    for index in 0..num_columns {
        let column_pointer = *on_columns.add(index);
        if column_pointer.is_null() {
            return None;
        }

        let column = CStr::from_ptr(column_pointer).to_str().ok()?;
        column_names.push(column.to_owned());
    }

    Some(column_names)
}

/// Run exactly one SDK merge insert over a schema-bearing reader
fn execute_merge_insert(
    table: lancedb_sdk::Table,
    reader: Box<dyn RecordBatchReader + Send>,
    on_columns: Vec<String>,
    settings: MergeInsertSettings,
) -> lancedb_sdk::error::Result<lancedb_sdk::table::MergeResult> {
    run_blocking(async move {
        let on_columns: Vec<&str> = on_columns.iter().map(String::as_str).collect();
        let mut builder = table.merge_insert(&on_columns);

        if settings.when_matched_update_all {
            match settings.update_condition {
                Some(MergeUpdateCondition::Expr(expr)) => {
                    builder.when_matched_update_all_expr(expr);
                }
                Some(MergeUpdateCondition::Sql(condition)) => {
                    builder.when_matched_update_all(Some(condition));
                }
                None => {
                    builder.when_matched_update_all(None);
                }
            }
        }
        if settings.when_not_matched_insert_all {
            builder.when_not_matched_insert_all();
        }
        if settings.when_not_matched_by_source_delete {
            match settings.when_not_matched_by_source_delete_expr {
                Some(expr) => {
                    builder.when_not_matched_by_source_delete_expr(expr);
                }
                None => {
                    builder.when_not_matched_by_source_delete(
                        settings.when_not_matched_by_source_delete_filter,
                    );
                }
            }
        }
        if let Some(timeout) = settings.timeout {
            builder.timeout(timeout);
        }
        if let Some(use_index) = settings.use_index {
            builder.use_index(use_index);
        }
        if let Some(retries) = settings.retries {
            // An explicit 0 reaches the SDK as a disabled retry budget; an
            // omitted retry leaves the SDK default in place.
            builder.retries(retries);
        }

        builder.execute(reader).await
    })
}

/// Merge data into table (upsert operation) using Arrow data
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `data` must be a valid pointer to LanceDBRecordBatchReader containing data to merge
/// - `on_columns` must be an array of valid null-terminated C strings containing column names
/// - `num_on_columns` must match the actual number of columns in the array
/// - `config.when_matched_update_all_condition`, when not NULL, must be a valid null-terminated
///   C string containing an SQL predicate
/// - `config.when_matched_update_all_expr`, when not NULL, must be a valid pointer returned from
///   `lancedb_expr_*` functions. It is not consumed, and remains owned by the caller
/// - the two conditions above are only used when `config.when_matched_update_all` is set,
///   and are mutually exclusive, setting both is an error
/// - `data` is always consumed, also when the other arguments are rejected
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_merge_insert(
    table: *const LanceDBTable,
    data: *mut LanceDBRecordBatchReader,
    on_columns: *const *const c_char,
    num_columns: usize,
    config: *const LanceDBMergeInsertConfig,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if data.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    // Take ownership of the data reader before anything else, so that it is freed
    // on every path, including the ones rejecting the rest of the arguments
    let data_box = Box::from_raw(data);

    if table.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Some(column_names) = parse_on_columns(on_columns, num_columns) else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };

    // A NULL config keeps the historical default upsert: update matching rows and
    // insert the rest
    let mut settings = MergeInsertSettings {
        when_matched_update_all: true,
        update_condition: None,
        when_not_matched_insert_all: true,
        when_not_matched_by_source_delete: false,
        when_not_matched_by_source_delete_filter: None,
        when_not_matched_by_source_delete_expr: None,
        timeout: None,
        use_index: None,
        retries: None,
    };

    if !config.is_null() {
        let config = &*config;
        settings.when_matched_update_all = config.when_matched_update_all != 0;
        settings.when_not_matched_insert_all = config.when_not_matched_insert_all != 0;

        // The update condition is only used when matched records are updated
        if settings.when_matched_update_all {
            let has_expr = !config.when_matched_update_all_expr.is_null();
            let has_sql = !config.when_matched_update_all_condition.is_null();

            // the two flavors of the condition are mutually exclusive
            if has_expr && has_sql {
                set_invalid_argument_message(error_message);
                return LanceDBError::InvalidArgument;
            }

            if has_expr {
                // The expression is borrowed, ownership stays with the caller
                settings.update_condition = Some(MergeUpdateCondition::Expr(
                    (*config.when_matched_update_all_expr).inner.clone(),
                ));
            } else if has_sql {
                let Ok(condition) =
                    CStr::from_ptr(config.when_matched_update_all_condition).to_str()
                else {
                    set_invalid_argument_message(error_message);
                    return LanceDBError::InvalidArgument;
                };
                settings.update_condition = Some(MergeUpdateCondition::Sql(condition.to_string()));
            }
        }
    }

    match execute_merge_insert(
        (*table).inner.clone(),
        data_box.into_inner(),
        column_names,
        settings,
    ) {
        Ok(_) => LanceDBError::Success,
        Err(error) => handle_error(&error, error_message),
    }
}

/// Parse the options shared by the merge insert entry points that expose actions
///
/// Conditions for disabled actions are ignored, as on the existing entry points.
/// The settings copy the DataFusion expression and the embedded C strings, so
/// nothing the caller owns is used once the merge runs on a worker thread.
unsafe fn parse_merge_insert_options(
    options: *const LanceDBMergeInsertOptions,
    by_source_delete_expr: *const LanceDBExpr,
    retries: *const u8,
    error_message: *mut *mut c_char,
) -> Option<MergeInsertSettings> {
    let mut settings = MergeInsertSettings {
        when_matched_update_all: true,
        update_condition: None,
        when_not_matched_insert_all: true,
        when_not_matched_by_source_delete: false,
        when_not_matched_by_source_delete_filter: None,
        when_not_matched_by_source_delete_expr: None,
        timeout: None,
        use_index: None,
        retries: if retries.is_null() {
            None
        } else {
            Some(*retries)
        },
    };

    // A NULL options pointer keeps the historical default upsert
    if options.is_null() {
        return Some(settings);
    }

    let options = &*options;
    settings.when_matched_update_all = options.when_matched_update_all != 0;
    settings.when_not_matched_insert_all = options.when_not_matched_insert_all != 0;
    settings.when_not_matched_by_source_delete = options.when_not_matched_by_source_delete != 0;

    if settings.when_matched_update_all && !options.when_matched_update_all_condition.is_null() {
        let Ok(condition) = CStr::from_ptr(options.when_matched_update_all_condition).to_str()
        else {
            set_invalid_argument_message(error_message);
            return None;
        };
        settings.update_condition = Some(MergeUpdateCondition::Sql(condition.to_string()));
    }

    if settings.when_not_matched_by_source_delete {
        let has_expr = !by_source_delete_expr.is_null();
        let has_sql = !options.when_not_matched_by_source_delete_filter.is_null();

        // The SQL filter and the expression are alternative forms of the same
        // condition, so enabling both at once is ambiguous.
        if has_expr && has_sql {
            set_invalid_argument_message(error_message);
            return None;
        }

        if has_expr {
            // The expression is borrowed, ownership stays with the caller
            settings.when_not_matched_by_source_delete_expr =
                Some((*by_source_delete_expr).inner.clone());
        } else if has_sql {
            let Ok(filter) =
                CStr::from_ptr(options.when_not_matched_by_source_delete_filter).to_str()
            else {
                set_invalid_argument_message(error_message);
                return None;
            };
            settings.when_not_matched_by_source_delete_filter = Some(filter.to_string());
        }
    }

    settings.use_index = match options.use_index {
        -1 => None,
        0 => Some(false),
        1 => Some(true),
        _ => {
            set_custom_error_message(
                error_message,
                "Invalid argument: use_index must be -1, 0, or 1",
            );
            return None;
        }
    };

    settings.timeout = match options.timeout_ms {
        -1 => None,
        timeout_ms if timeout_ms >= 0 => Some(Duration::from_millis(timeout_ms as u64)),
        _ => {
            set_custom_error_message(
                error_message,
                "Invalid argument: timeout_ms must be -1 or a non-negative number",
            );
            return None;
        }
    };

    Some(settings)
}

/// Merge data into table with explicit actions and a result
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `data` must be a valid pointer to a LanceDBRecordBatchReader. It carries both
///   the source schema and every source batch, so one call performs one SDK merge.
///   A reader over a schema-only Arrow IPC file is an empty source
/// - `on_columns` must be an array of `num_columns` valid null-terminated C strings
/// - `options`, when not NULL, must point to a readable `LanceDBMergeInsertOptions`.
///   Its conditions and filters are borrowed for the call
/// - `result_out` must be a valid pointer to receive the SDK result
/// - `data` is always consumed, also when the other arguments are rejected
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - `LANCEDB_SUCCESS` with `*result_out` filled from the SDK result
/// - `LANCEDB_INVALID_ARGUMENT` for a NULL pointer, an empty join-key list, a
///   non-UTF-8 string, or an out-of-range `use_index`/`timeout_ms` sentinel
/// - The SDK error code for a rejected merge
///
/// On entry, `*result_out` and the error message are cleared. The result is only
/// meaningful when the call succeeds. Free a returned error message with
/// `lancedb_free_string()`.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_merge_insert_with_result(
    table: *const LanceDBTable,
    data: *mut LanceDBRecordBatchReader,
    on_columns: *const *const c_char,
    num_columns: usize,
    options: *const LanceDBMergeInsertOptions,
    result_out: *mut LanceDBMergeInsertResult,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if !result_out.is_null() {
        *result_out = LanceDBMergeInsertResult::default();
    }
    clear_error_message(error_message);

    if data.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    // Take ownership of the data reader before anything else, so that it is freed
    // on every path, including the ones rejecting the rest of the arguments
    let data_box = Box::from_raw(data);

    if table.is_null() || result_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Some(column_names) = parse_on_columns(on_columns, num_columns) else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };

    let Some(settings) =
        parse_merge_insert_options(options, ptr::null(), ptr::null(), error_message)
    else {
        return LanceDBError::InvalidArgument;
    };

    match execute_merge_insert(
        (*table).inner.clone(),
        data_box.into_inner(),
        column_names,
        settings,
    ) {
        Ok(merge_result) => {
            *result_out = LanceDBMergeInsertResult {
                version: merge_result.version,
                num_inserted_rows: merge_result.num_inserted_rows,
                num_updated_rows: merge_result.num_updated_rows,
                num_deleted_rows: merge_result.num_deleted_rows,
                num_attempts: merge_result.num_attempts,
            };
            LanceDBError::Success
        }
        Err(error) => handle_error(&error, error_message),
    }
}

/// Merge data into table with the complete option set and an optional result
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `data` must be a valid pointer to a LanceDBRecordBatchReader. It carries both
///   the source schema and every source batch, so one call performs one SDK merge
/// - `on_columns` must be an array of `num_columns` valid null-terminated C strings
/// - `options`, when not NULL, must point to a readable `LanceDBMergeInsertOptions`.
///   Its actions, conditions, filters and timeout are borrowed for the call
/// - `retries`, when not NULL, points to a readable `u8` that overrides the SDK
///   remote transport retry budget. NULL keeps the SDK default, and a pointed-to
///   zero is an explicit disabled budget
/// - `when_not_matched_by_source_delete_expr`, when not NULL, must be a valid
///   pointer returned from `lancedb_expr_*`. It is borrowed for the call, not
///   consumed, and is only used when the by-source-delete action is enabled. It
///   is mutually exclusive with the SQL filter of that enabled action
/// - `result_out` can be NULL when the caller does not need the SDK result
/// - `data` is always consumed, also when the other arguments are rejected
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - `LANCEDB_SUCCESS` with `*result_out`, when non-NULL, filled from the SDK result
/// - `LANCEDB_INVALID_ARGUMENT` for a NULL pointer, an empty join-key list, a
///   non-UTF-8 string, both by-source-delete condition forms, or an out-of-range
///   `use_index`/`timeout_ms` sentinel
/// - The SDK error code for a rejected merge
///
/// On entry, a non-NULL `result_out` and the error message are cleared. The
/// result is only meaningful when the call succeeds. Free a returned error
/// message with `lancedb_free_string()`.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_merge_insert_with_options(
    table: *const LanceDBTable,
    data: *mut LanceDBRecordBatchReader,
    on_columns: *const *const c_char,
    num_columns: usize,
    options: *const LanceDBMergeInsertOptions,
    retries: *const u8,
    when_not_matched_by_source_delete_expr: *const LanceDBExpr,
    result_out: *mut LanceDBMergeInsertResultV2,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if !result_out.is_null() {
        *result_out = LanceDBMergeInsertResultV2::default();
    }
    clear_error_message(error_message);

    if data.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    // Take ownership of the data reader before anything else, so that it is freed
    // on every path, including the ones rejecting the rest of the arguments
    let data_box = Box::from_raw(data);

    if table.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Some(column_names) = parse_on_columns(on_columns, num_columns) else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };

    let Some(settings) = parse_merge_insert_options(
        options,
        when_not_matched_by_source_delete_expr,
        retries,
        error_message,
    ) else {
        return LanceDBError::InvalidArgument;
    };

    match execute_merge_insert(
        (*table).inner.clone(),
        data_box.into_inner(),
        column_names,
        settings,
    ) {
        Ok(merge_result) => {
            if !result_out.is_null() {
                *result_out = LanceDBMergeInsertResultV2 {
                    version: merge_result.version,
                    num_inserted_rows: merge_result.num_inserted_rows,
                    num_updated_rows: merge_result.num_updated_rows,
                    num_deleted_rows: merge_result.num_deleted_rows,
                    num_attempts: merge_result.num_attempts,
                    num_rows: merge_result.num_rows,
                };
            }
            LanceDBError::Success
        }
        Err(error) => handle_error(&error, error_message),
    }
}

/// Update option fields of `LanceDBUpdateOptions`
///
/// These values mirror the `LanceDBUpdateField` enumerators of the public header.
const UPDATE_RETRIES: u32 = 1 << 0;
const UPDATE_ALL_FIELDS: u32 = UPDATE_RETRIES;

/// Options for `lancedb_table_update_with_options`
///
/// `set_fields` selects the overrides; a field whose bit is not set keeps the
/// SDK default, so an omitted retry stays distinct from an explicit 0.
///
/// `retries` is a failed-attempt threshold, not a replay count. For a sequence
/// of retryable HTTP status responses, the SDK increments its request-failure
/// counter before testing it against the budget: with repeated 409 responses, 1
/// returns the first failure without resending, while 3 can resend twice and
/// returns the third failure.
#[repr(C)]
#[derive(Debug, Copy, Clone, Default)]
pub struct LanceDBUpdateOptions {
    /// Bitmask of `LanceDBUpdateField` values; 0 uses every default
    pub set_fields: u32,
    /// Per-call remote failed-attempt threshold; 0 disables retries. Embedded
    /// tables ignore it.
    pub retries: u8,
}

/// Result of an update operation.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LanceDBUpdateResult {
    /// Number of rows changed by the update. A legacy remote empty response
    /// can leave this at zero, which then means unknown rather than no rows.
    pub rows_updated: u64,
    /// Table version committed by the update. A legacy remote empty response
    /// can leave this at zero, which then means unknown.
    pub version: u64,
}

/// Paired C arrays that describe one update's assignments
struct UpdateAssignmentInput {
    columns: *const *const c_char,
    expressions: *const *const c_char,
    num_assignments: usize,
}

/// Run one SDK update from the C argument layout
///
/// The caller decides whether a result pointer is required. `result_out` is
/// written only after a successful commit, so a failure leaves it unchanged.
unsafe fn execute_update(
    table: *const LanceDBTable,
    input: UpdateAssignmentInput,
    predicate: *const c_char,
    options: *const LanceDBUpdateOptions,
    result_out: *mut LanceDBUpdateResult,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null()
        || input.columns.is_null()
        || input.expressions.is_null()
        || input.num_assignments == 0
    {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let retries = if options.is_null() {
        None
    } else {
        let options = &*options;
        let unknown = options.set_fields & !UPDATE_ALL_FIELDS;
        if unknown != 0 {
            set_custom_error_message(
                error_message,
                &format!("unknown update option bits: 0x{unknown:x}"),
            );
            return LanceDBError::InvalidArgument;
        }
        if options.set_fields & UPDATE_RETRIES != 0 {
            Some(options.retries)
        } else {
            None
        }
    };

    let mut assignments = Vec::with_capacity(input.num_assignments);
    for i in 0..input.num_assignments {
        let column_ptr = *input.columns.add(i);
        let expression_ptr = *input.expressions.add(i);
        if column_ptr.is_null() || expression_ptr.is_null() {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        }

        let (Ok(column), Ok(expression)) = (
            CStr::from_ptr(column_ptr).to_str(),
            CStr::from_ptr(expression_ptr).to_str(),
        ) else {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        };

        if column.is_empty() {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        }

        assignments.push((column.to_string(), expression.to_string()));
    }

    let predicate = if predicate.is_null() {
        None
    } else {
        let Ok(predicate) = CStr::from_ptr(predicate).to_str() else {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        };
        // An empty predicate is the documented "update all rows" form.
        if predicate.is_empty() {
            None
        } else {
            Some(predicate.to_string())
        }
    };

    let tbl = (*table).inner.clone();

    match run_blocking(async move {
        let mut builder = tbl.update();
        if let Some(predicate) = predicate {
            builder = builder.only_if(predicate);
        }
        if let Some(retries) = retries {
            // An explicit 0 reaches the SDK as a disabled retry budget; an
            // omitted retry leaves the SDK default in place.
            builder = builder.retries(retries);
        }
        for (column, expression) in assignments {
            // The input order only preserves the caller's column/expression pairing.
            // The SDK evaluates every expression against the original row.
            builder = builder.column(column, expression);
        }
        builder.execute().await
    }) {
        Ok(update_result) => {
            if !result_out.is_null() {
                *result_out = LanceDBUpdateResult {
                    rows_updated: update_result.rows_updated,
                    version: update_result.version,
                };
            }
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Update rows in a table using SQL expressions
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `columns` and `expressions` must point to arrays of `num_assignments` valid
///   null-terminated C strings, with `columns[i]` assigned the value of `expressions[i]`.
///   The inputs are paired by index; the SDK evaluates every expression against the
///   original row, so assignments do not observe each other
/// - `num_assignments` must be greater than zero
/// - `predicate`, when not NULL, must be a valid null-terminated C string containing an SQL
///   predicate. An empty predicate updates all rows
/// - `result_out` must be a valid pointer to receive the operation result
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_update(
    table: *const LanceDBTable,
    columns: *const *const c_char,
    expressions: *const *const c_char,
    num_assignments: usize,
    predicate: *const c_char,
    result_out: *mut LanceDBUpdateResult,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if result_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    execute_update(
        table,
        UpdateAssignmentInput {
            columns,
            expressions,
            num_assignments,
        },
        predicate,
        ptr::null(),
        result_out,
        error_message,
    )
}

/// Update rows in a table using SQL expressions, with options and an optional result
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `columns` and `expressions` must point to arrays of `num_assignments` valid
///   null-terminated C strings, with `columns[i]` assigned the value of `expressions[i]`.
///   The inputs are paired by index; the SDK evaluates every expression against the
///   original row, so assignments do not observe each other
/// - `num_assignments` must be greater than zero
/// - `predicate`, when not NULL, must be a valid null-terminated C string containing an SQL
///   predicate. An empty predicate updates all rows
/// - `options`, when not NULL, must point to a valid `LanceDBUpdateOptions`
/// - `result_out` can be NULL when the caller does not need the result
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_update_with_options(
    table: *const LanceDBTable,
    columns: *const *const c_char,
    expressions: *const *const c_char,
    num_assignments: usize,
    predicate: *const c_char,
    options: *const LanceDBUpdateOptions,
    result_out: *mut LanceDBUpdateResult,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    execute_update(
        table,
        UpdateAssignmentInput {
            columns,
            expressions,
            num_assignments,
        },
        predicate,
        options,
        result_out,
        error_message,
    )
}

/// Create a RecordBatchReader from Arrow C ABI structures
///
/// # Safety
/// - `array` must be a valid pointer to FFI_ArrowArray containing the record batch data
/// - `schema` must be a valid pointer to FFI_ArrowSchema containing the schema
/// - `reader_out` must be a valid pointer to receive the created reader
/// - `error_message` can be NULL to ignore detailed error messages
/// - The caller is responsible for ensuring the array and schema are properly formatted
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_record_batch_reader_from_arrow(
    array: *const arrow_array::ffi::FFI_ArrowArray,
    schema: *const arrow_schema::ffi::FFI_ArrowSchema,
    reader_out: *mut *mut LanceDBRecordBatchReader,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if array.is_null() || schema.is_null() || reader_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    // Import the schema from C ABI
    let imported_schema = match Schema::try_from(&*schema) {
        Ok(schema) => std::sync::Arc::new(schema),
        Err(e) => {
            return handle_error(
                &lancedb_sdk::error::Error::Arrow { source: e },
                error_message,
            );
        }
    };

    // Import the array from C ABI and convert to RecordBatch
    // We need to create owned copies of the FFI structures for the conversion
    let array_ffi = unsafe { ptr::read(array) };
    let record_batch = match arrow_array::ffi::from_ffi(array_ffi, &*schema) {
        Ok(array_data) => {
            // Convert the imported array data to a StructArray, then to RecordBatch
            let struct_array = StructArray::from(array_data);
            RecordBatch::from(&struct_array)
        }
        Err(e) => {
            return handle_error(
                &lancedb_sdk::error::Error::Arrow { source: e },
                error_message,
            );
        }
    };

    // Note: According to Arrow C ABI specification, this function consumes the array.
    // The caller should not call the release function after passing the array here.

    // Create a RecordBatchReader that yields this single batch
    struct SingleBatchReader {
        schema: std::sync::Arc<Schema>,
        batch: Option<RecordBatch>,
        exhausted: bool,
    }

    impl Iterator for SingleBatchReader {
        type Item = Result<RecordBatch, ArrowError>;

        fn next(&mut self) -> Option<Self::Item> {
            if self.exhausted {
                None
            } else {
                self.exhausted = true;
                self.batch.take().map(Ok)
            }
        }
    }

    impl RecordBatchReader for SingleBatchReader {
        fn schema(&self) -> std::sync::Arc<Schema> {
            self.schema.clone()
        }
    }

    let reader = SingleBatchReader {
        schema: imported_schema.clone(),
        batch: Some(record_batch),
        exhausted: false,
    };

    let wrapper = Box::new(LanceDBRecordBatchReader::new(Box::new(reader)));

    *reader_out = Box::into_raw(wrapper);
    LanceDBError::Success
}

/// Free a RecordBatchReader wrapper
///
/// # Safety
/// - `reader` must be a valid pointer returned from `lancedb_record_batch_reader_new`
/// - `reader` must not be used after calling this function
#[no_mangle]
pub unsafe extern "C" fn lancedb_record_batch_reader_free(reader: *mut LanceDBRecordBatchReader) {
    if !reader.is_null() {
        let _ = Box::from_raw(reader);
    }
}

/// Free Arrow C ABI schema
///
/// # Safety
/// - `schema` must be a valid pointer returned by LanceDB functions
/// - `schema` must not be used after calling this function
#[no_mangle]
pub unsafe extern "C" fn lancedb_free_arrow_schema(
    schema: *mut arrow_schema::ffi::FFI_ArrowSchema,
) {
    if !schema.is_null() {
        let _ = Box::from_raw(schema);
    }
}

/// Free one Arrow C ABI array returned by a blob fetch function
///
/// # Safety
/// - `array` must be a valid pointer returned by LanceDB functions
/// - `array` must not be used after calling this function
#[no_mangle]
pub unsafe extern "C" fn lancedb_free_arrow_array(array: *mut arrow_array::ffi::FFI_ArrowArray) {
    if !array.is_null() {
        let _ = Box::from_raw(array);
    }
}

/* ========== TABLE UTILITY OPERATIONS ========== */

/// Get table version
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
///
/// # Returns
/// - Table version number on success, 0 on failure
///
/// A version is never 0 for a valid table, so 0 is a safe failure sentinel. Use
/// `lancedb_table_version_with_status` when the failure details are needed.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_version(table: *const LanceDBTable) -> u64 {
    if table.is_null() {
        return 0;
    }

    let tbl = (*table).inner.clone();

    run_blocking(async move { tbl.version().await }).unwrap_or(0)
}

/// Get table version, preserving failures
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `version_out` must be a valid pointer to receive the table version
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
///
/// On success, `version_out` is set to the table version. On failure,
/// `version_out` is left unchanged, so a caller can keep its own sentinel there.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_version_with_status(
    table: *const LanceDBTable,
    version_out: *mut u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || version_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.version().await }) {
        Ok(version) => {
            *version_out = version;
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Count rows in table
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
///
/// # Returns
/// - Number of rows in table on success, 0 on failure (or empty table)
///
/// Use `lancedb_table_count_rows_with_status` when an empty table must be told
/// apart from a failed call.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_count_rows(table: *const LanceDBTable) -> u64 {
    if table.is_null() {
        return 0;
    }

    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.count_rows(None).await }) {
        Ok(count) => count as u64,
        Err(_) => 0,
    }
}

/// Count rows in table, preserving failures
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `count_out` must be a valid pointer to receive the row count
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
///
/// On success, `count_out` is set to the number of rows, which is 0 for an empty
/// table. On failure, `count_out` is left unchanged.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_count_rows_with_status(
    table: *const LanceDBTable,
    count_out: *mut usize,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || count_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.count_rows(None).await }) {
        Ok(count) => {
            *count_out = count;
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Count rows in table matching an optional SQL filter, preserving failures
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `filter`, when not NULL, must be a valid null-terminated C string containing an
///   SQL predicate. A NULL filter counts every row; a non-NULL string, including an
///   empty one, is passed to the SDK unchanged
/// - `count_out` must be a valid pointer to receive the row count
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
///
/// On success, `count_out` is set to the number of matching rows, which is 0 when
/// none match. On failure, `count_out` is left unchanged.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_count_rows_filtered(
    table: *const LanceDBTable,
    filter: *const c_char,
    count_out: *mut usize,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || count_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let filter = if filter.is_null() {
        None
    } else {
        let Ok(filter) = CStr::from_ptr(filter).to_str() else {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        };
        Some(filter.to_owned())
    };

    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.count_rows(filter).await }) {
        Ok(count) => {
            *count_out = count;
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Statistics on the number of rows in table fragments, part of `LanceDBTableStats`
#[repr(C)]
#[derive(Debug)]
pub struct LanceDBFragmentSummaryStats {
    pub min: usize,
    pub max: usize,
    pub mean: usize,
    pub p25: usize,
    pub p50: usize,
    pub p75: usize,
    pub p99: usize,
}

/// Statistics on table fragments, part of `LanceDBTableStats`
#[repr(C)]
#[derive(Debug)]
pub struct LanceDBFragmentStats {
    pub num_fragments: usize,
    pub num_small_fragments: usize,
    pub lengths: LanceDBFragmentSummaryStats,
}

/// Table statistics returned by `lancedb_table_stats`
#[repr(C)]
#[derive(Debug)]
pub struct LanceDBTableStats {
    pub total_bytes: usize,
    pub num_rows: usize,
    /// Rows marked as deleted but not yet compacted away, or -1 if unknown
    pub num_deleted_rows: i64,
    pub num_indices: usize,
    pub fragment_stats: LanceDBFragmentStats,
}

/// Get table statistics
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `stats_out` must be a valid pointer to receive the statistics
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_stats(
    table: *const LanceDBTable,
    stats_out: *mut LanceDBTableStats,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || stats_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();

    // The SDK's native stats already count the rows recorded in the deletion
    // files of the underlying lance dataset, so reuse that count instead of
    // reading the dataset again. Remote tables do not expose their dataset,
    // so their count stays unknown even if the SDK reports one.
    let is_native = tbl.dataset().is_some();
    let stats = match run_blocking(async move { tbl.stats().await }) {
        Ok(stats) => stats,
        Err(e) => return handle_error(&e, error_message),
    };
    let num_deleted_rows = if is_native {
        stats.num_deleted_rows.map_or(-1, |count| count as i64)
    } else {
        -1
    };

    let lengths = &stats.fragment_stats.lengths;
    *stats_out = LanceDBTableStats {
        total_bytes: stats.total_bytes,
        num_rows: stats.num_rows,
        num_deleted_rows,
        num_indices: stats.num_indices,
        fragment_stats: LanceDBFragmentStats {
            num_fragments: stats.fragment_stats.num_fragments,
            num_small_fragments: stats.fragment_stats.num_small_fragments,
            lengths: LanceDBFragmentSummaryStats {
                min: lengths.min,
                max: lengths.max,
                mean: lengths.mean,
                p25: lengths.p25,
                p50: lengths.p50,
                p75: lengths.p75,
                p99: lengths.p99,
            },
        },
    };

    LanceDBError::Success
}

/// Result of a delete operation.
///
/// Every field is copied unchanged from the SDK's `DeleteResult`; this layer
/// does not fill in or synthesize a value. The SDK defaults each field missing
/// from a remote response to zero independently: a version-only response leaves
/// `num_deleted_rows` at zero, and a count-only response leaves `version` at
/// zero. Zero can mean "not reported"; a reported `num_deleted_rows` of zero is
/// also valid when no rows matched. An empty legacy response leaves both fields
/// zero.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LanceDBDeleteResult {
    /// Rows deleted; 0 may mean not reported by a remote response.
    pub num_deleted_rows: u64,
    /// Commit version; 0 may mean not reported by a remote response.
    pub version: u64,
}

/// Run one SDK delete with an SQL predicate
///
/// `result_out` is written only after a successful commit, so a failure leaves
/// it unchanged. The caller decides whether the result is required.
unsafe fn execute_sql_delete(
    table: *const LanceDBTable,
    predicate: *const c_char,
    result_out: *mut LanceDBDeleteResult,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || predicate.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Ok(predicate_str) = CStr::from_ptr(predicate).to_str() else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };

    let tbl = (*table).inner.clone();
    let predicate = predicate_str.to_string();

    match run_blocking(async move { tbl.delete(&predicate).await }) {
        Ok(delete_result) => {
            if !result_out.is_null() {
                *result_out = LanceDBDeleteResult {
                    num_deleted_rows: delete_result.num_deleted_rows,
                    version: delete_result.version,
                };
            }
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Run one SDK delete with a DataFusion expression
///
/// The expression is consumed on every path. `result_out` is written only after
/// a successful commit, so a failure leaves it unchanged.
unsafe fn execute_df_delete(
    table: *const LanceDBTable,
    expr: *mut LanceDBExpr,
    result_out: *mut LanceDBDeleteResult,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if expr.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let expr_box = Box::from_raw(expr);

    if table.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }
    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.delete(&expr_box.inner).await }) {
        Ok(delete_result) => {
            if !result_out.is_null() {
                *result_out = LanceDBDeleteResult {
                    num_deleted_rows: delete_result.num_deleted_rows,
                    version: delete_result.version,
                };
            }
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Delete rows from table based on predicate
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `predicate` must be a valid null-terminated C string containing SQL WHERE clause
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_delete(
    table: *const LanceDBTable,
    predicate: *const c_char,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    execute_sql_delete(table, predicate, ptr::null_mut(), error_message)
}

/// Delete rows from table based on predicate, with an optional SDK result
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `predicate` must be a valid null-terminated C string containing SQL WHERE clause
/// - `result_out` can be NULL when the caller does not need the result
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_delete_with_result(
    table: *const LanceDBTable,
    predicate: *const c_char,
    result_out: *mut LanceDBDeleteResult,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    execute_sql_delete(table, predicate, result_out, error_message)
}

/// Delete rows from table using a DataFusion expression
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `expr` must be a valid pointer returned from `lancedb_expr_*` functions
/// - `expr` is consumed by this function; do not use or free it after calling
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_df_delete(
    table: *const LanceDBTable,
    expr: *mut LanceDBExpr,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    execute_df_delete(table, expr, ptr::null_mut(), error_message)
}

/// Delete rows from table using a DataFusion expression, with an optional SDK result
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `expr` must be a valid pointer returned from `lancedb_expr_*` functions
/// - `expr` is consumed by this function on every path; do not use or free it after calling
/// - `result_out` can be NULL when the caller does not need the result
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_df_delete_with_result(
    table: *const LanceDBTable,
    expr: *mut LanceDBExpr,
    result_out: *mut LanceDBDeleteResult,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    execute_df_delete(table, expr, result_out, error_message)
}

/// Vector search using nearest_to with full result conversion
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `vector` must be a valid pointer to array of floats
/// - `dimension` must match the actual dimension of the vector column
/// - `limit` must be > 0
/// - `result_arrays` must be a valid pointer to receive Arrow C ABI array results
/// - `result_schema` must be a valid pointer to receive single Arrow C ABI schema
/// - `count_out` must be a valid pointer to receive the number of result batches
///
/// # Returns
/// - Error code indicating success or failure
/// - Caller must free arrays with `lancedb_free_arrow_arrays` and schema with `lancedb_free_arrow_schema`
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_nearest_to(
    table: *const LanceDBTable,
    vector: *const f32,
    dimension: usize,
    limit: usize,
    column: *const c_char,
    result_arrays: *mut *mut *mut arrow_array::ffi::FFI_ArrowArray,
    result_schema: *mut *mut arrow_schema::ffi::FFI_ArrowSchema,
    count_out: *mut usize,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null()
        || vector.is_null()
        || dimension == 0
        || limit == 0
        || result_arrays.is_null()
        || result_schema.is_null()
        || count_out.is_null()
    {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();
    let vec_slice = std::slice::from_raw_parts(vector, dimension);
    let vec_data: Vec<f32> = vec_slice.to_vec();

    let column_name = if column.is_null() {
        None
    } else {
        match CStr::from_ptr(column).to_str() {
            Ok(s) => Some(s.to_string()),
            Err(_) => {
                set_invalid_argument_message(error_message);
                return LanceDBError::InvalidArgument;
            }
        }
    };

    match run_blocking(async move {
        let mut query = tbl.query().limit(limit).nearest_to(vec_data)?;

        if let Some(col) = column_name {
            query = query.column(&col);
        }

        let batches: Vec<RecordBatch> = query.execute().await?.try_collect().await?;
        Ok::<Vec<RecordBatch>, lancedb_sdk::error::Error>(batches)
    }) {
        Ok(batches) => {
            let count = batches.len();
            *count_out = count;

            if count == 0 {
                *result_arrays = ptr::null_mut();
                *result_schema = ptr::null_mut();
                return LanceDBError::Success;
            }

            // Get schema from first batch (all batches have same schema)
            let schema = batches[0].schema();
            let ffi_schema = match arrow_schema::ffi::FFI_ArrowSchema::try_from(&*schema) {
                Ok(schema) => Box::new(schema),
                Err(_) => {
                    set_unknown_error_message(error_message);
                    return LanceDBError::Unknown;
                }
            };
            *result_schema = Box::into_raw(ffi_schema);

            // Allocate array for Arrow C ABI array structures
            let arrays_ptr =
                libc::malloc(count * std::mem::size_of::<*mut arrow_array::ffi::FFI_ArrowArray>())
                    as *mut *mut arrow_array::ffi::FFI_ArrowArray;
            if arrays_ptr.is_null() {
                // Clean up schema on allocation failure
                let _ = Box::from_raw(*result_schema);
                *result_schema = ptr::null_mut();
                set_unknown_error_message(error_message);
                return LanceDBError::Unknown;
            }

            for (i, batch) in batches.into_iter().enumerate() {
                // Convert RecordBatch to StructArray first, then to FFI_ArrowArray
                let struct_array: StructArray = batch.clone().into();
                let array_data: lancedb_sdk::arrow::arrow_data::ArrayData =
                    struct_array.into_data();
                let ffi_array = Box::new(arrow_array::ffi::FFI_ArrowArray::new(&array_data));
                *arrays_ptr.add(i) = Box::into_raw(ffi_array);
            }

            *result_arrays = arrays_ptr;
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// C-compatible version information struct
#[repr(C)]
pub struct LanceDBVersion {
    pub version: u64,
    pub timestamp_seconds: i64,
    pub timestamp_nanos: u32,
}

/// C-compatible per-version metadata struct
#[repr(C)]
pub struct LanceDBVersionMetadata {
    pub keys: *mut *mut c_char,
    pub values: *mut *mut c_char,
    pub count: usize,
}

/// List all versions of the table
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `versions_out` must be a valid pointer to receive the array of LanceDBVersion structs
/// - `metadata_out` can be NULL to skip per-version metadata
/// - `count_out` must be a valid pointer to receive the count
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_list_versions(
    table: *const LanceDBTable,
    versions_out: *mut *mut LanceDBVersion,
    metadata_out: *mut *mut LanceDBVersionMetadata,
    count_out: *mut usize,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || versions_out.is_null() || count_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();
    let include_metadata = !metadata_out.is_null();

    match run_blocking(async move { tbl.list_versions().await }) {
        Ok(versions) => {
            let count = versions.len();
            *count_out = count;

            if count == 0 {
                *versions_out = ptr::null_mut();
                if include_metadata {
                    *metadata_out = ptr::null_mut();
                }
                return LanceDBError::Success;
            }

            // Allocate array of LanceDBVersion structs
            let versions_array =
                libc::malloc(count * std::mem::size_of::<LanceDBVersion>()) as *mut LanceDBVersion;
            if versions_array.is_null() {
                set_unknown_error_message(error_message);
                return LanceDBError::Unknown;
            }

            // Allocate metadata array if requested
            let metadata_array = if include_metadata {
                let arr = libc::malloc(count * std::mem::size_of::<LanceDBVersionMetadata>())
                    as *mut LanceDBVersionMetadata;
                if arr.is_null() {
                    libc::free(versions_array as *mut libc::c_void);
                    set_unknown_error_message(error_message);
                    return LanceDBError::Unknown;
                }
                arr
            } else {
                ptr::null_mut()
            };

            for (i, ver) in versions.into_iter().enumerate() {
                let dest = &mut *versions_array.add(i);
                dest.version = ver.version;
                dest.timestamp_seconds = ver.timestamp.timestamp();
                dest.timestamp_nanos = ver.timestamp.timestamp_subsec_nanos();

                if include_metadata {
                    let md = &mut *metadata_array.add(i);
                    let metadata_count = ver.metadata.len();
                    md.count = metadata_count;

                    if metadata_count == 0 {
                        md.keys = ptr::null_mut();
                        md.values = ptr::null_mut();
                    } else {
                        let keys_array =
                            libc::malloc(metadata_count * std::mem::size_of::<*mut c_char>())
                                as *mut *mut c_char;
                        let values_array =
                            libc::malloc(metadata_count * std::mem::size_of::<*mut c_char>())
                                as *mut *mut c_char;

                        if keys_array.is_null() || values_array.is_null() {
                            if !keys_array.is_null() {
                                libc::free(keys_array as *mut libc::c_void);
                            }
                            if !values_array.is_null() {
                                libc::free(values_array as *mut libc::c_void);
                            }
                            // Clean up previously allocated metadata
                            for j in 0..i {
                                free_version_metadata(&*metadata_array.add(j));
                            }
                            libc::free(metadata_array as *mut libc::c_void);
                            libc::free(versions_array as *mut libc::c_void);
                            set_unknown_error_message(error_message);
                            return LanceDBError::Unknown;
                        }

                        for (j, (key, value)) in ver.metadata.into_iter().enumerate() {
                            let c_key = CString::new(key).unwrap_or_default();
                            let c_value = CString::new(value).unwrap_or_default();
                            *keys_array.add(j) = c_key.into_raw();
                            *values_array.add(j) = c_value.into_raw();
                        }

                        md.keys = keys_array;
                        md.values = values_array;
                    }
                }
            }

            *versions_out = versions_array;
            if include_metadata {
                *metadata_out = metadata_array;
            }
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Helper to free metadata arrays of a single LanceDBVersionMetadata
unsafe fn free_version_metadata(md: &LanceDBVersionMetadata) {
    if !md.keys.is_null() {
        for j in 0..md.count {
            let key_ptr = *md.keys.add(j);
            if !key_ptr.is_null() {
                let _ = CString::from_raw(key_ptr);
            }
        }
        libc::free(md.keys as *mut libc::c_void);
    }
    if !md.values.is_null() {
        for j in 0..md.count {
            let val_ptr = *md.values.add(j);
            if !val_ptr.is_null() {
                let _ = CString::from_raw(val_ptr);
            }
        }
        libc::free(md.values as *mut libc::c_void);
    }
}

/// Free versions array returned by lancedb_table_list_versions
///
/// # Safety
/// - `versions` must be a pointer returned by `lancedb_table_list_versions`
/// - `count` must match the count returned by `lancedb_table_list_versions`
#[no_mangle]
pub unsafe extern "C" fn lancedb_free_versions(versions: *mut LanceDBVersion, count: usize) {
    let _ = count;
    if !versions.is_null() {
        libc::free(versions as *mut libc::c_void);
    }
}

/// Free version metadata array returned by lancedb_table_list_versions
///
/// # Safety
/// - `metadata` must be a pointer returned by `lancedb_table_list_versions`
/// - `count` must match the count returned by `lancedb_table_list_versions`
/// - Safe to call with NULL pointer
#[no_mangle]
pub unsafe extern "C" fn lancedb_free_version_metadata(
    metadata: *mut LanceDBVersionMetadata,
    count: usize,
) {
    if !metadata.is_null() {
        for i in 0..count {
            free_version_metadata(&*metadata.add(i));
        }
        libc::free(metadata as *mut libc::c_void);
    }
}

/* ========== TABLE HISTORY OPERATIONS ========== */

/// C-compatible tag information struct
///
/// The array and its strings are read-only to C callers and owned by the
/// library. Free them with `lancedb_free_tags`.
#[repr(C)]
pub struct LanceDBTag {
    pub name: *const c_char,
    pub version: u64,
    pub manifest_size: u64,
    pub branch: *const c_char,
}

/// Source kind for `lancedb_table_create_branch`
///
/// The kind selects which fields of `LanceDBBranchSource` are read. The SDK
/// distinguishes a version on the current branch, a global tag, and an explicit
/// branch with an optional version.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub enum LanceDBBranchSourceKind {
    Version = 0,
    Tag = 1,
    Branch = 2,
}

impl LanceDBBranchSourceKind {
    /// Convert the raw C value, rejecting anything outside the public header.
    fn from_c_int(value: c_int) -> Option<Self> {
        match value {
            0 => Some(Self::Version),
            1 => Some(Self::Tag),
            2 => Some(Self::Branch),
            _ => None,
        }
    }
}

/// Source reference for `lancedb_table_create_branch`
///
/// Only the fields selected by `kind` are read; the caller may leave the other
/// fields uninitialized. For `LANCEDB_BRANCH_SOURCE_VERSION`, `has_version`
/// must be nonzero and `version` is read. For `LANCEDB_BRANCH_SOURCE_TAG`, only
/// `name` is read. For `LANCEDB_BRANCH_SOURCE_BRANCH`, `name` and `has_version`
/// are read, and `version` is read only when `has_version` is nonzero.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct LanceDBBranchSource {
    pub kind: c_int,
    pub name: *const c_char,
    pub has_version: c_int,
    pub version: u64,
}

/// Optional version for `lancedb_table_checkout_branch`
///
/// `has_version` set to 0 checks out the branch head. Any other value pins the
/// returned handle to `version`, which makes it read-only. `version` is read
/// only when `has_version` is nonzero.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct LanceDBBranchCheckoutOptions {
    pub has_version: c_int,
    pub version: u64,
}

/// Branch metadata returned by `lancedb_table_list_branches`
///
/// The array, every string and every metadata array are owned by the result.
/// Free them with `lancedb_free_branches`. `manifest_size` is the parent
/// version's manifest size in bytes at divergence.
#[repr(C)]
pub struct LanceDBBranch {
    pub name: *const c_char,
    pub parent_branch: *const c_char,
    pub parent_version: u64,
    pub created_at: u64,
    pub manifest_size: u64,
    pub metadata_keys: *const *const c_char,
    pub metadata_values: *const *const c_char,
    pub metadata_count: usize,
}

/// Check out a specific version of the table
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_checkout(
    table: *const LanceDBTable,
    version: u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.checkout(version).await }) {
        Ok(()) => LanceDBError::Success,
        Err(e) => handle_error(&e, error_message),
    }
}

/// Check out the version referenced by a tag
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `tag` must be a valid null-terminated C string
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_checkout_tag(
    table: *const LanceDBTable,
    tag: *const c_char,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || tag.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Ok(tag_str) = CStr::from_ptr(tag).to_str() else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };
    let tag = tag_str.to_string();

    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.checkout_tag(&tag).await }) {
        Ok(()) => LanceDBError::Success,
        Err(e) => handle_error(&e, error_message),
    }
}

/// Return the table to the latest version
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_checkout_latest(
    table: *const LanceDBTable,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.checkout_latest().await }) {
        Ok(()) => LanceDBError::Success,
        Err(e) => handle_error(&e, error_message),
    }
}

/// Restore the table to the currently checked out version
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_restore(
    table: *const LanceDBTable,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.restore().await }) {
        Ok(()) => LanceDBError::Success,
        Err(e) => handle_error(&e, error_message),
    }
}

/// List all tags of the table
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `tags_out` must be a valid pointer to receive the read-only array of LanceDBTag structs
/// - `count_out` must be a valid pointer to receive the count
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_list_tags(
    table: *const LanceDBTable,
    tags_out: *mut *const LanceDBTag,
    count_out: *mut usize,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || tags_out.is_null() || count_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();

    let tags = match run_blocking(async move {
        let tags = tbl.tags().await?;
        tags.list().await
    }) {
        Ok(tags) => tags,
        Err(e) => return handle_error(&e, error_message),
    };

    // Convert everything before allocating so that a string conversion failure
    // cannot leave a partially initialized array behind.
    let mut entries: Vec<(CString, u64, u64, Option<CString>)> = Vec::with_capacity(tags.len());
    for (name, contents) in tags {
        let Ok(name) = CString::new(name) else {
            set_unknown_error_message(error_message);
            return LanceDBError::Unknown;
        };
        let branch = match contents.branch {
            Some(branch) => match CString::new(branch) {
                Ok(branch) => Some(branch),
                Err(_) => {
                    set_unknown_error_message(error_message);
                    return LanceDBError::Unknown;
                }
            },
            None => None,
        };
        entries.push((
            name,
            contents.version,
            contents.manifest_size as u64,
            branch,
        ));
    }

    let count = entries.len();
    if count == 0 {
        *tags_out = ptr::null();
        *count_out = 0;
        return LanceDBError::Success;
    }

    let tags_array = libc::malloc(count * std::mem::size_of::<LanceDBTag>()) as *mut LanceDBTag;
    if tags_array.is_null() {
        set_unknown_error_message(error_message);
        return LanceDBError::Unknown;
    }

    for (i, (name, version, manifest_size, branch)) in entries.into_iter().enumerate() {
        let dest = &mut *tags_array.add(i);
        dest.name = name.into_raw() as *const c_char;
        dest.version = version;
        dest.manifest_size = manifest_size;
        dest.branch = match branch {
            Some(branch) => branch.into_raw() as *const c_char,
            None => ptr::null(),
        };
    }

    *tags_out = tags_array as *const LanceDBTag;
    *count_out = count;
    LanceDBError::Success
}

/// Get the version referenced by a tag
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `tag` must be a valid null-terminated C string
/// - `version_out` must be a valid pointer to receive the tag's version
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_get_tag_version(
    table: *const LanceDBTable,
    tag: *const c_char,
    version_out: *mut u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || tag.is_null() || version_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Ok(tag_str) = CStr::from_ptr(tag).to_str() else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };
    let tag = tag_str.to_string();

    let tbl = (*table).inner.clone();

    match run_blocking(async move {
        let tags = tbl.tags().await?;
        tags.get_version(&tag).await
    }) {
        Ok(version) => {
            *version_out = version;
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Create a tag for a table version
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `tag` must be a valid null-terminated C string
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_create_tag(
    table: *const LanceDBTable,
    tag: *const c_char,
    version: u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || tag.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Ok(tag_str) = CStr::from_ptr(tag).to_str() else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };
    let tag = tag_str.to_string();

    let tbl = (*table).inner.clone();

    match run_blocking(async move {
        let mut tags = tbl.tags().await?;
        tags.create(&tag, version).await
    }) {
        Ok(()) => LanceDBError::Success,
        Err(e) => handle_error(&e, error_message),
    }
}

/// Delete a tag from the table
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `tag` must be a valid null-terminated C string
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_delete_tag(
    table: *const LanceDBTable,
    tag: *const c_char,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || tag.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Ok(tag_str) = CStr::from_ptr(tag).to_str() else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };
    let tag = tag_str.to_string();

    let tbl = (*table).inner.clone();

    match run_blocking(async move {
        let mut tags = tbl.tags().await?;
        tags.delete(&tag).await
    }) {
        Ok(()) => LanceDBError::Success,
        Err(e) => handle_error(&e, error_message),
    }
}

/// Update an existing tag to reference another table version
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `tag` must be a valid null-terminated C string
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_update_tag(
    table: *const LanceDBTable,
    tag: *const c_char,
    version: u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || tag.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Ok(tag_str) = CStr::from_ptr(tag).to_str() else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };
    let tag = tag_str.to_string();

    let tbl = (*table).inner.clone();

    match run_blocking(async move {
        let mut tags = tbl.tags().await?;
        tags.update(&tag, version).await
    }) {
        Ok(()) => LanceDBError::Success,
        Err(e) => handle_error(&e, error_message),
    }
}

/// Reclaim a tag string allocated by lancedb_table_list_tags
unsafe fn free_tag_string(value: *const c_char) {
    if !value.is_null() {
        let _ = CString::from_raw(value as *mut c_char);
    }
}

/// Free tag array returned by lancedb_table_list_tags
///
/// # Safety
/// - `tags` must be a read-only pointer returned by `lancedb_table_list_tags`
/// - `count` must match the count returned by `lancedb_table_list_tags`
/// - Safe to call with NULL pointer
#[no_mangle]
pub unsafe extern "C" fn lancedb_free_tags(tags: *const LanceDBTag, count: usize) {
    if tags.is_null() {
        return;
    }

    for i in 0..count {
        let tag = &*tags.add(i);
        free_tag_string(tag.name);
        free_tag_string(tag.branch);
    }
    libc::free(tags as *mut libc::c_void);
}

/* ========== TABLE BRANCH OPERATIONS ========== */

/// Owned strings for one branch while the list result is being prepared
struct PreparedBranch {
    name: CString,
    parent_branch: Option<CString>,
    parent_version: u64,
    created_at: u64,
    manifest_size: u64,
    metadata: Vec<(CString, CString)>,
}

/// Convert a branch source from its C representation into the SDK reference
///
/// Only the fields selected by `kind` are read. The caller may leave the other
/// fields uninitialized, so this function never forms a reference to the whole
/// C struct.
unsafe fn branch_ref_from_source(source: *const LanceDBBranchSource) -> Result<Ref, &'static str> {
    let kind = ptr::addr_of!((*source).kind).read();
    let Some(kind) = LanceDBBranchSourceKind::from_c_int(kind) else {
        return Err("branch source kind is not a LanceDBBranchSourceKind value");
    };

    match kind {
        LanceDBBranchSourceKind::Version => {
            let has_version = ptr::addr_of!((*source).has_version).read();
            if has_version == 0 {
                return Err("branch source version is required");
            }
            let version = ptr::addr_of!((*source).version).read();
            Ok(Ref::VersionNumber(version))
        }
        LanceDBBranchSourceKind::Tag => {
            let name = ptr::addr_of!((*source).name).read();
            if name.is_null() {
                return Err("branch source tag name is required");
            }
            let name = CStr::from_ptr(name)
                .to_str()
                .map_err(|_| "branch source tag name is not valid UTF-8")?;
            Ok(Ref::Tag(name.to_string()))
        }
        LanceDBBranchSourceKind::Branch => {
            let name = ptr::addr_of!((*source).name).read();
            if name.is_null() {
                return Err("branch source branch name is required");
            }
            let name = CStr::from_ptr(name)
                .to_str()
                .map_err(|_| "branch source branch name is not valid UTF-8")?;
            let has_version = ptr::addr_of!((*source).has_version).read();
            let version = if has_version != 0 {
                Some(ptr::addr_of!((*source).version).read())
            } else {
                None
            };
            Ok(Ref::Version(Some(name.to_string()), version))
        }
    }
}

/// Create a new branch and return a handle scoped to it
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `name` must be a valid null-terminated C string
/// - `source` must point to a valid LanceDBBranchSource
/// - `table_out` must be a valid pointer to receive the new table handle
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_create_branch(
    table: *const LanceDBTable,
    name: *const c_char,
    source: *const LanceDBBranchSource,
    table_out: *mut *mut LanceDBTable,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || name.is_null() || source.is_null() || table_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Ok(name) = CStr::from_ptr(name).to_str() else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };
    let from = match branch_ref_from_source(source) {
        Ok(from) => from,
        Err(message) => {
            set_custom_error_message(error_message, message);
            return LanceDBError::InvalidArgument;
        }
    };

    let name = name.to_string();
    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.create_branch(&name, from).await }) {
        Ok(branch) => {
            *table_out = Box::into_raw(Box::new(LanceDBTable { inner: branch }));
            LanceDBError::Success
        }
        Err(error) => handle_error(&error, error_message),
    }
}

/// Check out a branch and return a handle scoped to it
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `name` must be a valid null-terminated C string
/// - `options` must point to a valid LanceDBBranchCheckoutOptions
/// - `table_out` must be a valid pointer to receive the new table handle
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_checkout_branch(
    table: *const LanceDBTable,
    name: *const c_char,
    options: *const LanceDBBranchCheckoutOptions,
    table_out: *mut *mut LanceDBTable,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || name.is_null() || options.is_null() || table_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Ok(name) = CStr::from_ptr(name).to_str() else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };
    let has_version = ptr::addr_of!((*options).has_version).read();
    let version = if has_version != 0 {
        Some(ptr::addr_of!((*options).version).read())
    } else {
        None
    };

    let name = name.to_string();
    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.checkout_branch(&name, version).await }) {
        Ok(branch) => {
            *table_out = Box::into_raw(Box::new(LanceDBTable { inner: branch }));
            LanceDBError::Success
        }
        Err(error) => handle_error(&error, error_message),
    }
}

/// List the branches of the table
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `branches_out` must be a valid pointer to receive the read-only array
/// - `count_out` must be a valid pointer to receive the number of branches
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_list_branches(
    table: *const LanceDBTable,
    branches_out: *mut *const LanceDBBranch,
    count_out: *mut usize,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || branches_out.is_null() || count_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();
    let mut branches: Vec<_> = match run_blocking(async move { tbl.list_branches().await }) {
        Ok(branches) => branches.into_iter().collect(),
        Err(error) => return handle_error(&error, error_message),
    };
    branches.sort_by(|left, right| left.0.cmp(&right.0));

    // Convert everything before allocating so that a string conversion failure
    // cannot leave a partially initialized result behind.
    let mut entries = Vec::with_capacity(branches.len());
    for (name, contents) in branches {
        let Ok(name) = CString::new(name) else {
            set_unknown_error_message(error_message);
            return LanceDBError::Unknown;
        };
        let parent_branch = match contents.parent_branch {
            Some(parent) => match CString::new(parent) {
                Ok(parent) => Some(parent),
                Err(_) => {
                    set_unknown_error_message(error_message);
                    return LanceDBError::Unknown;
                }
            },
            None => None,
        };

        let mut metadata: Vec<_> = contents.metadata.into_iter().collect();
        metadata.sort_by(|left, right| left.0.cmp(&right.0));
        let mut metadata_entries = Vec::with_capacity(metadata.len());
        for (key, value) in metadata {
            let (Ok(key), Ok(value)) = (CString::new(key), CString::new(value)) else {
                set_unknown_error_message(error_message);
                return LanceDBError::Unknown;
            };
            metadata_entries.push((key, value));
        }

        entries.push(PreparedBranch {
            name,
            parent_branch,
            parent_version: contents.parent_version,
            created_at: contents.create_at,
            manifest_size: contents.manifest_size as u64,
            metadata: metadata_entries,
        });
    }

    let count = entries.len();
    if count == 0 {
        *branches_out = ptr::null();
        *count_out = 0;
        return LanceDBError::Success;
    }

    let branches_array =
        libc::malloc(count * std::mem::size_of::<LanceDBBranch>()) as *mut LanceDBBranch;
    if branches_array.is_null() {
        set_unknown_error_message(error_message);
        return LanceDBError::Unknown;
    }

    // Allocate every metadata array before any ownership is transferred, so a
    // partial allocation can still be cleaned up without touching records that
    // have not been initialized yet.
    let mut metadata_arrays: Vec<(*mut *const c_char, *mut *const c_char)> =
        Vec::with_capacity(count);
    for entry in &entries {
        let metadata_count = entry.metadata.len();
        if metadata_count == 0 {
            metadata_arrays.push((ptr::null_mut(), ptr::null_mut()));
            continue;
        }

        let keys = libc::calloc(metadata_count, std::mem::size_of::<*const c_char>())
            as *mut *const c_char;
        let values = libc::calloc(metadata_count, std::mem::size_of::<*const c_char>())
            as *mut *const c_char;
        if keys.is_null() || values.is_null() {
            if !keys.is_null() {
                libc::free(keys as *mut libc::c_void);
            }
            if !values.is_null() {
                libc::free(values as *mut libc::c_void);
            }
            for (allocated_keys, allocated_values) in &metadata_arrays {
                if !allocated_keys.is_null() {
                    libc::free(*allocated_keys as *mut libc::c_void);
                }
                if !allocated_values.is_null() {
                    libc::free(*allocated_values as *mut libc::c_void);
                }
            }
            libc::free(branches_array as *mut libc::c_void);
            set_unknown_error_message(error_message);
            return LanceDBError::Unknown;
        }
        metadata_arrays.push((keys, values));
    }

    // All allocations and conversions succeeded. Transfer the strings and write
    // fully initialized records into the uninitialized allocation.
    for (branch_index, (entry, (metadata_keys, metadata_values))) in
        entries.into_iter().zip(metadata_arrays).enumerate()
    {
        let PreparedBranch {
            name,
            parent_branch,
            parent_version,
            created_at,
            manifest_size,
            metadata,
        } = entry;
        let metadata_count = metadata.len();
        let name = name.into_raw();
        let parent_branch = parent_branch.map_or(ptr::null(), |parent| parent.into_raw());
        for (index, (key, value)) in metadata.into_iter().enumerate() {
            *metadata_keys.add(index) = key.into_raw();
            *metadata_values.add(index) = value.into_raw();
        }

        ptr::write(
            branches_array.add(branch_index),
            LanceDBBranch {
                name,
                parent_branch,
                parent_version,
                created_at,
                manifest_size,
                metadata_keys,
                metadata_values,
                metadata_count,
            },
        );
    }

    *branches_out = branches_array as *const LanceDBBranch;
    *count_out = count;
    LanceDBError::Success
}

/// Reclaim a branch string allocated by `lancedb_table_list_branches`
unsafe fn free_branch_string(value: *const c_char) {
    if !value.is_null() {
        let _ = CString::from_raw(value as *mut c_char);
    }
}

/// Free the arrays owned by a branch list
unsafe fn free_branch_arrays(branches: *mut LanceDBBranch, count: usize) {
    for i in 0..count {
        let branch = &*branches.add(i);
        if !branch.metadata_keys.is_null() {
            libc::free(branch.metadata_keys as *mut libc::c_void);
        }
        if !branch.metadata_values.is_null() {
            libc::free(branch.metadata_values as *mut libc::c_void);
        }
    }
    libc::free(branches as *mut libc::c_void);
}

/// Free branch metadata returned by `lancedb_table_list_branches`
///
/// # Safety
/// - `branches` must be a pointer returned by `lancedb_table_list_branches`
/// - `count` must match the count returned by `lancedb_table_list_branches`
/// - Safe to call with NULL pointer
#[no_mangle]
pub unsafe extern "C" fn lancedb_free_branches(branches: *const LanceDBBranch, count: usize) {
    if branches.is_null() {
        return;
    }

    for i in 0..count {
        let branch = &*branches.add(i);
        free_branch_string(branch.name);
        free_branch_string(branch.parent_branch);
        for index in 0..branch.metadata_count {
            free_branch_string(*branch.metadata_keys.add(index));
            free_branch_string(*branch.metadata_values.add(index));
        }
    }
    free_branch_arrays(branches as *mut LanceDBBranch, count);
}

/// Delete a branch from the table
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `name` must be a valid null-terminated C string
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_delete_branch(
    table: *const LanceDBTable,
    name: *const c_char,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || name.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Ok(name) = CStr::from_ptr(name).to_str() else {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    };

    let name = name.to_string();
    let tbl = (*table).inner.clone();

    match run_blocking(async move { tbl.delete_branch(&name).await }) {
        Ok(()) => LanceDBError::Success,
        Err(error) => handle_error(&error, error_message),
    }
}

/// Get the branch a table handle is scoped to
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `branch_out` must be a valid pointer to receive the branch name
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_current_branch(
    table: *const LanceDBTable,
    branch_out: *mut *mut c_char,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if branch_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    *branch_out = ptr::null_mut();
    if table.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }
    match (*table).inner.current_branch() {
        Some(branch) => match CString::new(branch) {
            Ok(branch) => {
                *branch_out = branch.into_raw();
                LanceDBError::Success
            }
            Err(_) => {
                set_unknown_error_message(error_message);
                LanceDBError::Unknown
            }
        },
        None => LanceDBError::Success,
    }
}

/* ========== TABLE METADATA OPERATIONS ========== */

/// Get table metadata as key-value pairs
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `filter_keys` can be NULL to get all metadata; if non-NULL, `filter_count` must be > 0
/// - `keys_out`, `values_out`, and `count_out` must be valid pointers
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
/// - The caller is responsible for freeing the returned arrays using `lancedb_free_metadata`
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_get_metadata(
    table: *const LanceDBTable,
    filter_keys: *const *const c_char,
    filter_count: usize,
    keys_out: *mut *mut *mut c_char,
    values_out: *mut *mut *mut c_char,
    count_out: *mut usize,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null()
        || keys_out.is_null()
        || values_out.is_null()
        || count_out.is_null()
        || (filter_keys.is_null() && filter_count > 0)
        || (!filter_keys.is_null() && filter_count == 0)
    {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let tbl = &(*table).inner;

    let ds = match tbl.dataset() {
        Some(ds) => ds,
        None => {
            set_not_supported_message(error_message);
            return LanceDBError::NotSupported;
        }
    };

    // Parse the filter keys synchronously (raw pointers stay on this thread)
    let filter: Option<Vec<String>> = if !filter_keys.is_null() && filter_count > 0 {
        let mut keys = Vec::with_capacity(filter_count);
        for i in 0..filter_count {
            let key_ptr = *filter_keys.add(i);
            if key_ptr.is_null() {
                set_invalid_argument_message(error_message);
                return LanceDBError::InvalidArgument;
            }
            let Ok(key_str) = CStr::from_ptr(key_ptr).to_str() else {
                set_invalid_argument_message(error_message);
                return LanceDBError::InvalidArgument;
            };
            keys.push(key_str.to_string());
        }
        Some(keys)
    } else {
        None
    };

    // The dataset read guard cannot leave the worker thread: copy the
    // matching entries out while holding it.
    let ds = ds.clone();
    let entries: Vec<(String, String)> = match run_blocking(async move {
        let guard = ds.get().await?;
        let metadata = &guard.manifest().table_metadata;
        let entries = match &filter {
            Some(keys) => keys
                .iter()
                .filter_map(|k| metadata.get(k).map(|v| (k.clone(), v.clone())))
                .collect(),
            None => metadata
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        };
        Ok(entries)
    }) {
        Ok(entries) => entries,
        Err(e) => return handle_error(&e, error_message),
    };

    let count = entries.len();
    *count_out = count;

    if count == 0 {
        *keys_out = ptr::null_mut();
        *values_out = ptr::null_mut();
        return LanceDBError::Success;
    }

    // Allocate arrays
    let keys_array = libc::malloc(count * std::mem::size_of::<*mut c_char>()) as *mut *mut c_char;
    let values_array = libc::malloc(count * std::mem::size_of::<*mut c_char>()) as *mut *mut c_char;

    if keys_array.is_null() || values_array.is_null() {
        if !keys_array.is_null() {
            libc::free(keys_array as *mut libc::c_void);
        }
        if !values_array.is_null() {
            libc::free(values_array as *mut libc::c_void);
        }
        set_unknown_error_message(error_message);
        return LanceDBError::Unknown;
    }

    for (i, (key, value)) in entries.iter().enumerate() {
        let c_key = CString::new(key.as_str()).unwrap_or_default();
        let c_value = CString::new(value.as_str()).unwrap_or_default();
        *keys_array.add(i) = c_key.into_raw();
        *values_array.add(i) = c_value.into_raw();
    }

    *keys_out = keys_array;
    *values_out = values_array;
    LanceDBError::Success
}

/// Set (upsert) table metadata key-value pairs
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `keys` and `values` must be arrays of valid null-terminated C strings
/// - `count` must match the actual number of entries in the arrays
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_set_metadata(
    table: *const LanceDBTable,
    keys: *const *const c_char,
    values: *const *const c_char,
    count: usize,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || keys.is_null() || values.is_null() || count == 0 {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    // Extract key-value pairs
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let key_ptr = *keys.add(i);
        let val_ptr = *values.add(i);
        if key_ptr.is_null() || val_ptr.is_null() {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        }

        let Ok(key_str) = CStr::from_ptr(key_ptr).to_str() else {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        };
        let Ok(val_str) = CStr::from_ptr(val_ptr).to_str() else {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        };

        entries.push(UpdateMapEntry {
            key: key_str.to_string(),
            value: Some(val_str.to_string()),
        });
    }

    let tbl = &(*table).inner;

    let ds = match tbl.dataset() {
        Some(ds) => ds,
        None => {
            set_not_supported_message(error_message);
            return LanceDBError::NotSupported;
        }
    };

    let ds = ds.clone();
    match run_blocking(async move {
        ds.ensure_mutable()?;
        let mut dataset = (*ds.get().await?).clone();
        dataset.update_metadata(entries).await?;
        ds.update(dataset);
        Ok::<_, lancedb_sdk::error::Error>(())
    }) {
        Ok(_) => LanceDBError::Success,
        Err(e) => handle_error(&e, error_message),
    }
}

/// Delete table metadata keys
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `keys` must be an array of valid null-terminated C strings
/// - `count` must match the actual number of keys in the array
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_delete_metadata(
    table: *const LanceDBTable,
    keys: *const *const c_char,
    count: usize,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || keys.is_null() || count == 0 {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    // Extract keys as delete entries (value = None)
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let key_ptr = *keys.add(i);
        if key_ptr.is_null() {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        }

        let Ok(key_str) = CStr::from_ptr(key_ptr).to_str() else {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        };

        entries.push(UpdateMapEntry {
            key: key_str.to_string(),
            value: None,
        });
    }

    let tbl = &(*table).inner;

    let ds = match tbl.dataset() {
        Some(ds) => ds,
        None => {
            set_not_supported_message(error_message);
            return LanceDBError::NotSupported;
        }
    };

    let ds = ds.clone();
    match run_blocking(async move {
        ds.ensure_mutable()?;
        let mut dataset = (*ds.get().await?).clone();
        dataset.update_metadata(entries).await?;
        ds.update(dataset);
        Ok::<_, lancedb_sdk::error::Error>(())
    }) {
        Ok(_) => LanceDBError::Success,
        Err(e) => handle_error(&e, error_message),
    }
}

/// Free metadata arrays returned by lancedb_table_get_metadata
///
/// # Safety
/// - `keys` and `values` must be pointers returned by `lancedb_table_get_metadata`
/// - `count` must match the count returned by `lancedb_table_get_metadata`
/// - Safe to call with NULL pointers
#[no_mangle]
pub unsafe extern "C" fn lancedb_free_metadata(
    keys: *mut *mut c_char,
    values: *mut *mut c_char,
    count: usize,
) {
    if !keys.is_null() {
        for i in 0..count {
            let key_ptr = *keys.add(i);
            if !key_ptr.is_null() {
                let _ = CString::from_raw(key_ptr);
            }
        }
        libc::free(keys as *mut libc::c_void);
    }
    if !values.is_null() {
        for i in 0..count {
            let val_ptr = *values.add(i);
            if !val_ptr.is_null() {
                let _ = CString::from_raw(val_ptr);
            }
        }
        libc::free(values as *mut libc::c_void);
    }
}

/* ========== SCHEMA EVOLUTION ========== */

/// One column alteration for `lancedb_table_alter_columns`.
#[repr(C)]
#[derive(Debug)]
pub struct LanceDBColumnAlteration {
    /// Existing column to alter.
    pub path: *const c_char,
    /// New column name, or NULL to leave the name unchanged.
    pub rename: *const c_char,
    /// 0 leaves nullability unchanged, 1 applies `nullable`.
    pub set_nullable: i32,
    /// New nullability when `set_nullable` is 1: 0 for NOT NULL, non-zero for NULL.
    pub nullable: i32,
}

/// One column alteration for `lancedb_table_alter_columns_with_cast`.
#[repr(C)]
#[derive(Debug)]
pub struct LanceDBColumnAlterationWithCast {
    /// Existing column to alter.
    pub path: *const c_char,
    /// New column name, or NULL to leave the name unchanged.
    pub rename: *const c_char,
    /// 0 leaves nullability unchanged, 1 applies `nullable`.
    pub set_nullable: i32,
    /// New nullability when `set_nullable` is 1: 0 for NOT NULL, non-zero for NULL.
    pub nullable: i32,
    /// Arrow C ABI schema holding exactly one field, or NULL to leave the type
    /// unchanged. Only that field's data type is used.
    pub cast_to: *const arrow_schema::ffi::FFI_ArrowSchema,
}

/// One field metadata key change for `lancedb_table_update_field_metadata`.
#[repr(C)]
#[derive(Debug)]
pub struct LanceDBFieldMetadataEntry {
    /// Metadata key to set or remove.
    pub key: *const c_char,
    /// New value, or NULL to remove the key.
    pub value: *const c_char,
}

/// One field metadata update for `lancedb_table_update_field_metadata`.
#[repr(C)]
#[derive(Debug)]
pub struct LanceDBFieldMetadataUpdate {
    /// Dot-separated path to the field, for example `address.zip`.
    pub path: *const c_char,
    /// Array of `num_entries` key changes applied in order.
    pub entries: *const LanceDBFieldMetadataEntry,
    /// Number of entries in `entries`.
    pub num_entries: usize,
    /// 0 merges the entries into the existing metadata; non-zero replaces the
    /// field's whole metadata map with them.
    pub replace: i32,
}

/// Read a required C string as UTF-8, reporting an invalid argument on failure.
pub(crate) unsafe fn required_c_string<'a>(
    value: *const c_char,
    error_message: *mut *mut c_char,
) -> Option<&'a str> {
    if value.is_null() {
        set_invalid_argument_message(error_message);
        return None;
    }

    match CStr::from_ptr(value).to_str() {
        Ok(value) => Some(value),
        Err(_) => {
            set_invalid_argument_message(error_message);
            None
        }
    }
}

/// Import an Arrow C ABI schema without consuming the caller's structure.
unsafe fn imported_arrow_schema(
    schema: *const arrow_schema::ffi::FFI_ArrowSchema,
    error_message: *mut *mut c_char,
) -> Option<Schema> {
    match Schema::try_from(&*schema) {
        Ok(schema) => Some(schema),
        Err(_) => {
            set_custom_error_message(error_message, "Failed to import Arrow schema from C ABI");
            None
        }
    }
}

/// Read the data type a cast alteration requests.
unsafe fn cast_data_type(
    schema: *const arrow_schema::ffi::FFI_ArrowSchema,
    error_message: *mut *mut c_char,
) -> Option<arrow_schema::DataType> {
    let schema = imported_arrow_schema(schema, error_message)?;
    if schema.fields().len() != 1 {
        set_custom_error_message(
            error_message,
            "The cast_to schema must contain exactly one field",
        );
        return None;
    }
    Some(schema.field(0).data_type().clone())
}

/// Validate and convert one column alteration at the FFI boundary.
unsafe fn parse_column_alteration(
    path: *const c_char,
    rename: *const c_char,
    set_nullable: i32,
    nullable: i32,
    cast_to: *const arrow_schema::ffi::FFI_ArrowSchema,
    error_message: *mut *mut c_char,
) -> Option<ColumnAlteration> {
    let path = required_c_string(path, error_message)?;
    if path.trim().is_empty() {
        set_invalid_argument_message(error_message);
        return None;
    }

    let rename = if rename.is_null() {
        None
    } else {
        let rename = required_c_string(rename, error_message)?;
        if rename.trim().is_empty() {
            set_invalid_argument_message(error_message);
            return None;
        }
        Some(rename.to_string())
    };

    let nullable = match set_nullable {
        0 => None,
        1 => Some(nullable != 0),
        _ => {
            set_invalid_argument_message(error_message);
            return None;
        }
    };

    let data_type = if cast_to.is_null() {
        None
    } else {
        Some(cast_data_type(cast_to, error_message)?)
    };

    if rename.is_none() && nullable.is_none() && data_type.is_none() {
        set_invalid_argument_message(error_message);
        return None;
    }

    let mut column = ColumnAlteration::new(path.to_string());
    if let Some(rename) = rename {
        column = column.rename(rename);
    }
    if let Some(nullable) = nullable {
        column = column.set_nullable(nullable);
    }
    if let Some(data_type) = data_type {
        column = column.cast_to(data_type);
    }
    Some(column)
}

/// Run the SDK alter-columns operation and report its commit version.
unsafe fn apply_column_alterations(
    table: *const LanceDBTable,
    alterations: Vec<ColumnAlteration>,
    version_out: *mut u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    let tbl = (*table).inner.clone();
    let result = run_blocking(async move { tbl.base_table().alter_columns(&alterations).await });

    match result {
        Ok(result) => {
            *version_out = result.version;
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Add new columns using SQL expressions
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `names` and `expressions` must point to arrays of `num_columns` valid
///   null-terminated C strings, with `names[i]` assigned the value of `expressions[i]`
/// - `num_columns` must be greater than zero
/// - `version_out` must be a valid pointer to receive the commit version
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_add_columns(
    table: *const LanceDBTable,
    names: *const *const c_char,
    expressions: *const *const c_char,
    num_columns: usize,
    version_out: *mut u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null()
        || names.is_null()
        || expressions.is_null()
        || num_columns == 0
        || version_out.is_null()
    {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let mut transforms = Vec::with_capacity(num_columns);
    for i in 0..num_columns {
        let Some(name) = required_c_string(*names.add(i), error_message) else {
            return LanceDBError::InvalidArgument;
        };
        let Some(expression) = required_c_string(*expressions.add(i), error_message) else {
            return LanceDBError::InvalidArgument;
        };
        if name.trim().is_empty() || expression.trim().is_empty() {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        }
        transforms.push((name.to_string(), expression.to_string()));
    }

    let tbl = (*table).inner.clone();
    let result = run_blocking(async move {
        tbl.base_table()
            .add_columns(NewColumnTransform::SqlExpressions(transforms), None)
            .await
    });

    match result {
        Ok(result) => {
            *version_out = result.version;
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Add typed columns whose existing rows read as NULL
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `schema` must be a valid pointer to an Arrow C ABI schema with at least one field
/// - `version_out` must be a valid pointer to receive the commit version
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_add_columns_all_nulls(
    table: *const LanceDBTable,
    schema: *const arrow_schema::ffi::FFI_ArrowSchema,
    version_out: *mut u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || schema.is_null() || version_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let Some(schema) = imported_arrow_schema(schema, error_message) else {
        return LanceDBError::InvalidArgument;
    };
    if schema.fields().is_empty() {
        set_custom_error_message(
            error_message,
            "The all-null column schema must contain at least one field",
        );
        return LanceDBError::InvalidArgument;
    }

    let tbl = (*table).inner.clone();
    let result = run_blocking(async move {
        tbl.base_table()
            .add_columns(NewColumnTransform::AllNulls(Arc::new(schema)), None)
            .await
    });

    match result {
        Ok(result) => {
            *version_out = result.version;
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

/// Alter column names and nullability
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `alterations` must point to an array of `num_alterations` entries
/// - Each `path` must be a valid null-terminated C string naming an existing column
/// - Each `rename`, when not NULL, must be a valid null-terminated C string
/// - Each entry must change the name or nullability
/// - `version_out` must be a valid pointer to receive the commit version
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_alter_columns(
    table: *const LanceDBTable,
    alterations: *const LanceDBColumnAlteration,
    num_alterations: usize,
    version_out: *mut u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || alterations.is_null() || num_alterations == 0 || version_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let mut parsed_alterations = Vec::with_capacity(num_alterations);
    for i in 0..num_alterations {
        let alteration = &*alterations.add(i);
        let Some(column) = parse_column_alteration(
            alteration.path,
            alteration.rename,
            alteration.set_nullable,
            alteration.nullable,
            ptr::null(),
            error_message,
        ) else {
            return LanceDBError::InvalidArgument;
        };
        parsed_alterations.push(column);
    }

    apply_column_alterations(table, parsed_alterations, version_out, error_message)
}

/// Alter column names, nullability, and data types
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `alterations` must point to an array of `num_alterations` entries
/// - Each `path` must be a valid null-terminated C string naming an existing column
/// - Each `rename`, when not NULL, must be a valid null-terminated C string
/// - Each `cast_to`, when not NULL, must point to an Arrow C ABI schema with exactly
///   one field; only that field's data type is used
/// - Each entry must change the name, nullability, or data type
/// - `version_out` must be a valid pointer to receive the commit version
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
///
/// The pinned embedded Lance backend rejects changing a currently nullable
/// field to NOT NULL in the same call as a cast, even when the field has no
/// NULL values. The SDK error is returned unchanged; apply the cast and the
/// nullability change in separate calls. Renaming a field, or relaxing a NOT
/// NULL field to NULL, can be combined with a cast.
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_alter_columns_with_cast(
    table: *const LanceDBTable,
    alterations: *const LanceDBColumnAlterationWithCast,
    num_alterations: usize,
    version_out: *mut u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || alterations.is_null() || num_alterations == 0 || version_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let mut parsed_alterations = Vec::with_capacity(num_alterations);
    for i in 0..num_alterations {
        let alteration = &*alterations.add(i);
        let Some(column) = parse_column_alteration(
            alteration.path,
            alteration.rename,
            alteration.set_nullable,
            alteration.nullable,
            alteration.cast_to,
            error_message,
        ) else {
            return LanceDBError::InvalidArgument;
        };
        parsed_alterations.push(column);
    }

    apply_column_alterations(table, parsed_alterations, version_out, error_message)
}

/// Drop columns from a table
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `columns` must point to an array of `num_columns` valid null-terminated C strings
/// - `num_columns` must be greater than zero and every name must be non-empty
/// - `version_out` must be a valid pointer to receive the commit version
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_drop_columns(
    table: *const LanceDBTable,
    columns: *const *const c_char,
    num_columns: usize,
    version_out: *mut u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || columns.is_null() || num_columns == 0 || version_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let mut column_names = Vec::with_capacity(num_columns);
    for i in 0..num_columns {
        let Some(name) = required_c_string(*columns.add(i), error_message) else {
            return LanceDBError::InvalidArgument;
        };
        if name.trim().is_empty() {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        }
        column_names.push(name.to_string());
    }

    let tbl = (*table).inner.clone();
    let result = run_blocking(async move {
        let column_names: Vec<&str> = column_names.iter().map(String::as_str).collect();
        tbl.base_table().drop_columns(&column_names).await
    });

    match result {
        Ok(result) => {
            *version_out = result.version;
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}
/// Update per-field metadata through the SDK
///
/// # Safety
/// - `table` must be a valid pointer returned from `lancedb_connection_open_table`
/// - `updates` must point to an array of `num_updates` entries
/// - Each `path` must be a valid non-empty null-terminated C string
/// - Each `entries` array and its strings are borrowed for the duration of the call
/// - `num_updates` must be greater than zero
/// - `version_out` must be a valid pointer to receive the commit version
/// - `error_message` can be NULL to ignore detailed error messages
///
/// # Returns
/// - Error code indicating success or failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_table_update_field_metadata(
    table: *const LanceDBTable,
    updates: *const LanceDBFieldMetadataUpdate,
    num_updates: usize,
    version_out: *mut u64,
    error_message: *mut *mut c_char,
) -> LanceDBError {
    if table.is_null() || updates.is_null() || num_updates == 0 || version_out.is_null() {
        set_invalid_argument_message(error_message);
        return LanceDBError::InvalidArgument;
    }

    let mut parsed_updates = Vec::with_capacity(num_updates);
    for i in 0..num_updates {
        let update = &*updates.add(i);
        let Some(path) = required_c_string(update.path, error_message) else {
            return LanceDBError::InvalidArgument;
        };
        if path.trim().is_empty() {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        }

        let replace = update.replace != 0;
        if update.entries.is_null() {
            if update.num_entries != 0 || !replace {
                set_invalid_argument_message(error_message);
                return LanceDBError::InvalidArgument;
            }
        } else if update.num_entries == 0 && !replace {
            set_invalid_argument_message(error_message);
            return LanceDBError::InvalidArgument;
        }

        let mut field_update = FieldMetadataUpdate::new(path.to_string());
        let mut seen_keys = HashSet::with_capacity(update.num_entries);
        for j in 0..update.num_entries {
            let entry = &*update.entries.add(j);
            let Some(key) = required_c_string(entry.key, error_message) else {
                return LanceDBError::InvalidArgument;
            };
            if key.trim().is_empty() {
                set_invalid_argument_message(error_message);
                return LanceDBError::InvalidArgument;
            }
            if !seen_keys.insert(key.to_string()) {
                set_custom_error_message(
                    error_message,
                    "Field metadata keys must be unique within one update",
                );
                return LanceDBError::InvalidArgument;
            }

            if entry.value.is_null() {
                field_update = field_update.remove(key);
            } else {
                let Some(value) = required_c_string(entry.value, error_message) else {
                    return LanceDBError::InvalidArgument;
                };
                field_update = field_update.set(key, value);
            }
        }
        if replace {
            field_update = field_update.replace();
        }
        parsed_updates.push(field_update);
    }

    let tbl = (*table).inner.clone();
    let result = run_blocking(async move {
        tbl.base_table()
            .update_field_metadata(&parsed_updates)
            .await
    });

    match result {
        Ok(result) => {
            *version_out = result.version;
            LanceDBError::Success
        }
        Err(e) => handle_error(&e, error_message),
    }
}

#[cfg(all(test, feature = "remote"))]
mod merge_insert_retry_tests;
