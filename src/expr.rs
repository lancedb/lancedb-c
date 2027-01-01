// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright The LanceDB Authors

//! DataFusion Expr C API for building filter expressions
//!
//! This module provides C-callable functions to construct DataFusion `Expr` values
//! that can be used as query filters via `lancedb_query_df_filter()`.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int};

use crate::error::set_invalid_argument_message;
use lancedb_sdk::datafusion::common::Column;
use lancedb_sdk::datafusion::logical_expr::expr::{BinaryExpr, ScalarFunction};
use lancedb_sdk::datafusion::logical_expr::{lit, Expr, Operator};

/// Opaque handle to a DataFusion Expr
pub struct LanceDBExpr {
    pub(crate) inner: Expr,
}

/// Binary operator enum for C API
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub enum LanceDBBinaryOp {
    Eq = 0,
    NotEq = 1,
    Lt = 2,
    LtEq = 3,
    Gt = 4,
    GtEq = 5,
    And = 6,
    Or = 7,
    Plus = 8,
    Minus = 9,
    Multiply = 10,
    Divide = 11,
    Modulo = 12,
}

impl LanceDBBinaryOp {
    /// Convert the raw C value, rejecting anything outside the public header.
    pub(crate) fn from_c_int(value: c_int) -> Option<Self> {
        match value {
            0 => Some(Self::Eq),
            1 => Some(Self::NotEq),
            2 => Some(Self::Lt),
            3 => Some(Self::LtEq),
            4 => Some(Self::Gt),
            5 => Some(Self::GtEq),
            6 => Some(Self::And),
            7 => Some(Self::Or),
            8 => Some(Self::Plus),
            9 => Some(Self::Minus),
            10 => Some(Self::Multiply),
            11 => Some(Self::Divide),
            12 => Some(Self::Modulo),
            _ => None,
        }
    }
}

impl From<LanceDBBinaryOp> for Operator {
    fn from(op: LanceDBBinaryOp) -> Self {
        match op {
            LanceDBBinaryOp::Eq => Operator::Eq,
            LanceDBBinaryOp::NotEq => Operator::NotEq,
            LanceDBBinaryOp::Lt => Operator::Lt,
            LanceDBBinaryOp::LtEq => Operator::LtEq,
            LanceDBBinaryOp::Gt => Operator::Gt,
            LanceDBBinaryOp::GtEq => Operator::GtEq,
            LanceDBBinaryOp::And => Operator::And,
            LanceDBBinaryOp::Or => Operator::Or,
            LanceDBBinaryOp::Plus => Operator::Plus,
            LanceDBBinaryOp::Minus => Operator::Minus,
            LanceDBBinaryOp::Multiply => Operator::Multiply,
            LanceDBBinaryOp::Divide => Operator::Divide,
            LanceDBBinaryOp::Modulo => Operator::Modulo,
        }
    }
}

/// Create a column reference expression
///
/// # Safety
/// - `name` must be a valid null-terminated C string
///
/// # Returns
/// - Non-null pointer to LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_column(name: *const c_char) -> *mut LanceDBExpr {
    if name.is_null() {
        return std::ptr::null_mut();
    }

    let name_str = match CStr::from_ptr(name).to_str() {
        Ok(s) => s,
        Err(_) => return std::ptr::null_mut(),
    };

    Box::into_raw(Box::new(LanceDBExpr {
        inner: Expr::Column(Column::from_qualified_name_ignore_case(name_str)),
    }))
}

/// Create a string literal expression
///
/// # Safety
/// - `value` must be a valid null-terminated C string
///
/// # Returns
/// - Non-null pointer to LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_literal_string(value: *const c_char) -> *mut LanceDBExpr {
    if value.is_null() {
        return std::ptr::null_mut();
    }

    let value_str = match CStr::from_ptr(value).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => return std::ptr::null_mut(),
    };

    Box::into_raw(Box::new(LanceDBExpr {
        inner: lit(value_str),
    }))
}

/// Create an integer literal expression (i64)
///
/// # Returns
/// - Non-null pointer to LanceDBExpr
#[no_mangle]
pub extern "C" fn lancedb_expr_literal_i64(value: i64) -> *mut LanceDBExpr {
    Box::into_raw(Box::new(LanceDBExpr { inner: lit(value) }))
}

/// Create a float literal expression (f64)
///
/// # Returns
/// - Non-null pointer to LanceDBExpr
#[no_mangle]
pub extern "C" fn lancedb_expr_literal_f64(value: f64) -> *mut LanceDBExpr {
    Box::into_raw(Box::new(LanceDBExpr { inner: lit(value) }))
}

/// Create a boolean literal expression
///
/// # Returns
/// - Non-null pointer to LanceDBExpr
#[no_mangle]
pub extern "C" fn lancedb_expr_literal_bool(value: bool) -> *mut LanceDBExpr {
    Box::into_raw(Box::new(LanceDBExpr { inner: lit(value) }))
}

/// Create a binary expression (left op right)
///
/// # Safety
/// - `left` and `right` must be valid pointers returned from lancedb_expr_* functions
/// - Both `left` and `right` are consumed by this function; do not use or free them after calling
///
/// # Returns
/// - Non-null pointer to LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_binary(
    left: *mut LanceDBExpr,
    op: c_int,
    right: *mut LanceDBExpr,
) -> *mut LanceDBExpr {
    let op = LanceDBBinaryOp::from_c_int(op);

    let left_expr = if !left.is_null() {
        Some(Box::from_raw(left).inner)
    } else {
        None
    };
    let right_expr = if !right.is_null() {
        Some(Box::from_raw(right).inner)
    } else {
        None
    };

    let (Some(left_expr), Some(right_expr)) = (left_expr, right_expr) else {
        return std::ptr::null_mut();
    };

    let Some(op) = op else {
        return std::ptr::null_mut();
    };

    Box::into_raw(Box::new(LanceDBExpr {
        inner: Expr::BinaryExpr(BinaryExpr::new(
            Box::new(left_expr),
            op.into(),
            Box::new(right_expr),
        )),
    }))
}

/// Create a NOT expression
///
/// # Safety
/// - `expr` must be a valid pointer returned from lancedb_expr_* functions
/// - `expr` is consumed by this function; do not use or free it after calling
///
/// # Returns
/// - Non-null pointer to LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_not(expr: *mut LanceDBExpr) -> *mut LanceDBExpr {
    if expr.is_null() {
        return std::ptr::null_mut();
    }

    let inner = Box::from_raw(expr).inner;

    Box::into_raw(Box::new(LanceDBExpr {
        inner: Expr::Not(Box::new(inner)),
    }))
}

/// Create an IS NULL expression
///
/// # Safety
/// - `expr` must be a valid pointer returned from lancedb_expr_* functions
/// - `expr` is consumed by this function; do not use or free it after calling
///
/// # Returns
/// - Non-null pointer to LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_is_null(expr: *mut LanceDBExpr) -> *mut LanceDBExpr {
    if expr.is_null() {
        return std::ptr::null_mut();
    }

    let inner = Box::from_raw(expr).inner;

    Box::into_raw(Box::new(LanceDBExpr {
        inner: Expr::IsNull(Box::new(inner)),
    }))
}

/// Create a STARTS WITH expression
///
/// # Safety
/// - `str_expr` must be a valid pointer returned from lancedb_expr_* functions
/// - `prefix_expr` must be a valid pointer returned from lancedb_expr_* functions
/// - Both inputs are consumed; do not use or free them after calling
/// - `error_message` may be NULL; otherwise it receives an error message on failure
///   that the caller must free with lancedb_free_string()
///
/// # Returns
/// - Non-null pointer to LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_starts_with(
    str_expr: *mut LanceDBExpr,
    prefix_expr: *mut LanceDBExpr,
    error_message: *mut *mut c_char,
) -> *mut LanceDBExpr {
    let str_e = if !str_expr.is_null() {
        Some(Box::from_raw(str_expr).inner)
    } else {
        None
    };

    let pre_e = if !prefix_expr.is_null() {
        Some(Box::from_raw(prefix_expr).inner)
    } else {
        None
    };

    let (Some(str_e), Some(pre_e)) = (str_e, pre_e) else {
        set_invalid_argument_message(error_message);
        return std::ptr::null_mut();
    };

    let udf = lancedb_sdk::datafusion::functions::string::starts_with();

    let func_expr = Expr::ScalarFunction(ScalarFunction::new_udf(udf, vec![str_e, pre_e]));

    Box::into_raw(Box::new(LanceDBExpr { inner: func_expr }))
}

/// Create an IS NOT NULL expression
///
/// # Safety
/// - `expr` must be a valid pointer returned from lancedb_expr_* functions
/// - `expr` is consumed by this function; do not use or free it after calling
///
/// # Returns
/// - Non-null pointer to LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_is_not_null(expr: *mut LanceDBExpr) -> *mut LanceDBExpr {
    if expr.is_null() {
        return std::ptr::null_mut();
    }

    let inner = Box::from_raw(expr).inner;

    Box::into_raw(Box::new(LanceDBExpr {
        inner: Expr::IsNotNull(Box::new(inner)),
    }))
}

/// Create an AND expression (convenience for binary AND)
///
/// # Safety
/// - `left` and `right` must be valid pointers returned from lancedb_expr_* functions
/// - Both are consumed by this function; do not use or free them after calling
///
/// # Returns
/// - Non-null pointer to LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_and(
    left: *mut LanceDBExpr,
    right: *mut LanceDBExpr,
) -> *mut LanceDBExpr {
    let left_expr = if !left.is_null() {
        Some(Box::from_raw(left).inner)
    } else {
        None
    };
    let right_expr = if !right.is_null() {
        Some(Box::from_raw(right).inner)
    } else {
        None
    };

    let (Some(left_expr), Some(right_expr)) = (left_expr, right_expr) else {
        return std::ptr::null_mut();
    };

    Box::into_raw(Box::new(LanceDBExpr {
        inner: left_expr.and(right_expr),
    }))
}

/// Create an OR expression (convenience for binary OR)
///
/// # Safety
/// - `left` and `right` must be valid pointers returned from lancedb_expr_* functions
/// - Both are consumed by this function; do not use or free them after calling
///
/// # Returns
/// - Non-null pointer to LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_or(
    left: *mut LanceDBExpr,
    right: *mut LanceDBExpr,
) -> *mut LanceDBExpr {
    let left_expr = if !left.is_null() {
        Some(Box::from_raw(left).inner)
    } else {
        None
    };
    let right_expr = if !right.is_null() {
        Some(Box::from_raw(right).inner)
    } else {
        None
    };

    let (Some(left_expr), Some(right_expr)) = (left_expr, right_expr) else {
        return std::ptr::null_mut();
    };

    Box::into_raw(Box::new(LanceDBExpr {
        inner: left_expr.or(right_expr),
    }))
}

/// Create an IN list expression (expr IN (value1, value2, ...))
///
/// # Safety
/// - `expr` must be a valid pointer returned from lancedb_expr_* functions
/// - `list` must be an array of valid pointers to LanceDBExpr
/// - `list_len` must match the actual number of elements in the array
/// - `expr` and all elements of `list` are consumed; do not use or free them after calling
///
/// # Returns
/// - Non-null pointer to LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_in_list(
    expr: *mut LanceDBExpr,
    list: *const *mut LanceDBExpr,
    list_len: usize,
    negated: bool,
    error_message: *mut *mut c_char,
) -> *mut LanceDBExpr {
    if expr.is_null() {
        set_invalid_argument_message(error_message);
        return std::ptr::null_mut();
    }

    let inner = Box::from_raw(expr).inner;

    if list.is_null() {
        set_invalid_argument_message(error_message);
        return std::ptr::null_mut();
    }

    let mut list_exprs = Vec::with_capacity(list_len);
    let mut has_null = false;
    for i in 0..list_len {
        let item = *list.add(i);
        if !item.is_null() {
            list_exprs.push(Box::from_raw(item).inner);
        } else {
            has_null = true;
        }
    }
    if has_null {
        set_invalid_argument_message(error_message);
        return std::ptr::null_mut();
    }

    Box::into_raw(Box::new(LanceDBExpr {
        inner: inner.in_list(list_exprs, negated),
    }))
}

/// Create an array_has expression: check if array column contains a value
///
/// # Safety
/// - `array_expr` must be a valid pointer returned from lancedb_expr_* functions (consumed)
/// - `value_expr` must be a valid pointer returned from lancedb_expr_* functions (consumed)
/// - Both inputs are consumed; do not use or free them after calling
///
/// # Returns
/// - Non-null pointer to LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_array_has(
    array_expr: *mut LanceDBExpr,
    value_expr: *mut LanceDBExpr,
    error_message: *mut *mut c_char,
) -> *mut LanceDBExpr {
    let arr = if !array_expr.is_null() {
        Some(Box::from_raw(array_expr).inner)
    } else {
        None
    };
    let val = if !value_expr.is_null() {
        Some(Box::from_raw(value_expr).inner)
    } else {
        None
    };

    let (Some(arr), Some(val)) = (arr, val) else {
        set_invalid_argument_message(error_message);
        return std::ptr::null_mut();
    };

    let udf = lancedb_sdk::datafusion::functions_nested::array_has::array_has_udf();
    let func_expr = Expr::ScalarFunction(ScalarFunction::new_udf(udf, vec![arr, val]));
    Box::into_raw(Box::new(LanceDBExpr { inner: func_expr }))
}

/// Clone an expression (creates an independent copy)
///
/// # Safety
/// - `expr` must be a valid pointer returned from lancedb_expr_* functions
/// - The original `expr` remains valid and must still be freed separately
///
/// # Returns
/// - Non-null pointer to a new LanceDBExpr on success, NULL on failure
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_clone(expr: *const LanceDBExpr) -> *mut LanceDBExpr {
    if expr.is_null() {
        return std::ptr::null_mut();
    }

    Box::into_raw(Box::new(LanceDBExpr {
        inner: (*expr).inner.clone(),
    }))
}

/// Free an expression
///
/// # Safety
/// - `expr` must be a valid pointer returned from lancedb_expr_* functions
/// - `expr` must not be used after calling this function
#[no_mangle]
pub unsafe extern "C" fn lancedb_expr_free(expr: *mut LanceDBExpr) {
    if !expr.is_null() {
        let _ = Box::from_raw(expr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::ffi::CString;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use arrow_array::{Int64Array, RecordBatch, RecordBatchIterator, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use futures::TryStreamExt;
    use lancedb_sdk::datafusion::common::TableReference;
    use lancedb_sdk::query::{ExecutableQuery, QueryBase};

    use crate::runtime::run_blocking;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir() -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "lancedb-c-expr-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        TempDir(path)
    }

    fn column_from_c(name: &str) -> Column {
        let c_name = CString::new(name).unwrap();
        let expr_ptr = unsafe { lancedb_expr_column(c_name.as_ptr()) };
        assert!(!expr_ptr.is_null());
        let expr = unsafe { Box::from_raw(expr_ptr) }.inner;
        match expr {
            Expr::Column(col) => col,
            other => panic!("expected Expr::Column, got {other:?}"),
        }
    }

    #[test]
    fn expr_column_preserves_case_and_qualifiers() {
        assert_eq!(column_from_c("userId"), Column::new_unqualified("userId"));
        assert_eq!(column_from_c("key"), Column::new_unqualified("key"));
        assert_eq!(column_from_c(""), Column::new_unqualified(""));
        assert_eq!(
            column_from_c("target.key"),
            Column::new(Some(TableReference::bare("target")), "key")
        );
        assert_eq!(
            column_from_c("target.userId"),
            Column::new(Some(TableReference::bare("target")), "userId")
        );
        assert_eq!(
            column_from_c("\"userId\""),
            Column::new_unqualified("userId")
        );
        assert_eq!(column_from_c("\"a.b\""), Column::new_unqualified("a.b"));
        assert!(unsafe { lancedb_expr_column(std::ptr::null()) }.is_null());
    }

    #[test]
    fn expr_column_filters_mixed_case_column_and_merge_insert() {
        let dir = temp_dir();
        let uri = dir.0.to_string_lossy().into_owned();

        let schema = Arc::new(Schema::new(vec![
            Field::new("userId", DataType::Utf8, false),
            Field::new("value", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(vec!["u1", "u2"])),
                Arc::new(Int64Array::from(vec![10, 20])),
            ],
        )
        .unwrap();

        let c_col = CString::new("userId").unwrap();
        let c_val = CString::new("u2").unwrap();
        let filter_ptr = unsafe {
            lancedb_expr_binary(
                lancedb_expr_column(c_col.as_ptr()),
                LanceDBBinaryOp::Eq as c_int,
                lancedb_expr_literal_string(c_val.as_ptr()),
            )
        };
        assert!(!filter_ptr.is_null());
        let filter_expr = unsafe { Box::from_raw(filter_ptr) }.inner;

        let c_target_col = CString::new("target.userId").unwrap();
        let c_target_val = CString::new("u1").unwrap();
        let merge_ptr = unsafe {
            lancedb_expr_binary(
                lancedb_expr_column(c_target_col.as_ptr()),
                LanceDBBinaryOp::Eq as c_int,
                lancedb_expr_literal_string(c_target_val.as_ptr()),
            )
        };
        assert!(!merge_ptr.is_null());
        let merge_expr = unsafe { Box::from_raw(merge_ptr) }.inner;

        run_blocking(async move {
            let conn = lancedb_sdk::connect(&uri).execute().await?;
            let table = conn.create_table("mixed_case", batch).execute().await?;

            let batches: Vec<RecordBatch> = table
                .query()
                .only_if_expr(filter_expr)
                .execute()
                .await?
                .try_collect()
                .await?;
            let total_rows: usize = batches.iter().map(|b| b.num_rows()).sum();
            assert_eq!(total_rows, 1);

            let update_batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(StringArray::from(vec!["u1", "u2"])),
                    Arc::new(Int64Array::from(vec![100, 200])),
                ],
            )
            .unwrap();
            let update_reader = RecordBatchIterator::new(vec![Ok(update_batch)], schema);
            let mut merge = table.merge_insert(&["userId"]);
            merge.when_matched_update_all_expr(merge_expr);
            let merge_res = merge.execute(Box::new(update_reader)).await?;
            assert_eq!(merge_res.num_updated_rows, 1);
            Ok(())
        })
        .unwrap();
    }
}
