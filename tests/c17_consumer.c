/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: Copyright The LanceDB Authors
 */

/* A minimal pure-C consumer used to compile-check the public header with a
 * strict C17 compiler and to exercise the C ABI without any C++ runtime. */

#include "lancedb.h"

#include <stdio.h>
#include <string.h>
#include <time.h>

#define LANCEDB_STRINGIFY_IMPL(value) #value
#define LANCEDB_STRINGIFY(value) LANCEDB_STRINGIFY_IMPL(value)
#define LANCEDB_VERSION_CORE                     \
  LANCEDB_STRINGIFY(LANCEDB_VERSION_MAJOR) "."  \
  LANCEDB_STRINGIFY(LANCEDB_VERSION_MINOR) "."  \
  LANCEDB_STRINGIFY(LANCEDB_VERSION_PATCH)

static int fail(const char* message) {
  fprintf(stderr, "FAIL: %s\n", message);
  return 1;
}

static void release_arrow_schema(struct ArrowSchema* schema) {
  schema->release = NULL;
}

static void release_arrow_array(struct ArrowArray* array) {
  array->release = NULL;
}

/* Build a two-row table with one text column for the index and query checks. */
static int create_text_table(
    LanceDBConnection* connection, const char* name, LanceDBTable** table_out) {
  const char text[] = "alpha betagamma";
  const int32_t text_offsets[] = {0, 10, 15};

  struct ArrowSchema text_schema = {
      .format = "u",
      .name = "text",
      .metadata = NULL,
      .flags = ARROW_FLAG_NULLABLE,
      .n_children = 0,
      .children = NULL,
      .dictionary = NULL,
      .release = release_arrow_schema,
      .private_data = NULL,
  };
  struct ArrowSchema* fields[] = {&text_schema};
  struct ArrowSchema schema = {
      .format = "+s",
      .name = "",
      .metadata = NULL,
      .flags = 0,
      .n_children = 1,
      .children = fields,
      .dictionary = NULL,
      .release = release_arrow_schema,
      .private_data = NULL,
  };

  const void* text_buffers[] = {NULL, text_offsets, text};
  struct ArrowArray text_array = {
      .length = 2,
      .null_count = 0,
      .offset = 0,
      .n_buffers = 3,
      .n_children = 0,
      .buffers = text_buffers,
      .children = NULL,
      .dictionary = NULL,
      .release = release_arrow_array,
      .private_data = NULL,
  };
  struct ArrowArray* children[] = {&text_array};
  const void* struct_buffers[] = {NULL};
  struct ArrowArray batch = {
      .length = 2,
      .null_count = 0,
      .offset = 0,
      .n_buffers = 1,
      .n_children = 1,
      .buffers = struct_buffers,
      .children = children,
      .dictionary = NULL,
      .release = release_arrow_array,
      .private_data = NULL,
  };

  LanceDBRecordBatchReader* reader = NULL;
  char* error_message = NULL;
  LanceDBError status = lancedb_record_batch_reader_from_arrow(
      (const FFI_ArrowArray*)&batch,
      (const FFI_ArrowSchema*)&schema,
      &reader,
      &error_message);
  if (status != LANCEDB_SUCCESS || reader == NULL || error_message != NULL) {
    lancedb_free_string(error_message);
    lancedb_record_batch_reader_free(reader);
    return fail("creating the C17 text table reader failed");
  }

  status = lancedb_table_create(connection, name,
                                (const FFI_ArrowSchema*)&schema, reader,
                                table_out, &error_message);
  if (status != LANCEDB_SUCCESS || *table_out == NULL || error_message != NULL) {
    lancedb_free_string(error_message);
    if (*table_out != NULL) {
      lancedb_table_free(*table_out);
      *table_out = NULL;
    }
    return fail("creating the C17 text table failed");
  }
  return 0;
}

static int run_scalar_index_case(LanceDBConnection* connection) {
  const char* table_name = "scalar_index_test";
  LanceDBTable* table = NULL;
  if (create_text_table(connection, table_name, &table) != 0) {
    return 1;
  }

  const char* columns[] = {"text"};
  LanceDBIndexOptions options = lancedb_index_options_default();
  options.name = "text_membership";
  LanceDBScalarIndexOptions scalar_options = lancedb_scalar_index_options_default();
  scalar_options.train = 0;
  scalar_options.bloom_filter_number_of_items = 2;
  scalar_options.has_bloom_filter_number_of_items = true;
  scalar_options.bloom_filter_probability = 0.01;

  int result = 0;
  char* error_message = NULL;
  const LanceDBError status = lancedb_table_create_index_with_scalar_options(
      table, columns, 1, LANCEDB_INDEX_BLOOM_FILTER, &options, &scalar_options, &error_message);
  if (status != LANCEDB_SUCCESS || error_message != NULL) {
    fprintf(stderr, "creating the C17 Bloom filter index failed: %s\n",
            error_message != NULL ? error_message : "no error message");
    result = 1;
  } else {
    LanceDBIndexStats stats = {0};
    const LanceDBError stats_status = lancedb_table_index_stats(table, options.name, &stats, NULL);
    if (stats_status != LANCEDB_SUCCESS || stats.index_type != LANCEDB_INDEX_BLOOM_FILTER ||
        stats.num_indexed_rows != 0 || stats.num_unindexed_rows != 2) {
      result = fail("the C17 Bloom filter index must be created without training");
    }
  }
  lancedb_free_string(error_message);
  lancedb_table_free(table);

  char* drop_error = NULL;
  const LanceDBError drop_status =
      lancedb_connection_drop_table(connection, table_name, NULL, &drop_error);
  if (result == 0 && (drop_status != LANCEDB_SUCCESS || drop_error != NULL)) {
    result = fail("dropping the C17 scalar index table failed");
  }
  lancedb_free_string(drop_error);
  return result;
}

static int create_phrase_fts_index(LanceDBTable* table) {
  const char* columns[] = {"text"};
  LanceDBIndexOptions options = lancedb_index_options_default();
  options.fts_with_position = 1;

  char* error_message = NULL;
  const LanceDBError status = lancedb_table_create_index(
      table, columns, 1, LANCEDB_INDEX_FTS, &options, &error_message);
  if (status != LANCEDB_SUCCESS || error_message != NULL) {
    lancedb_free_string(error_message);
    return fail("creating the C17 phrase full-text index failed");
  }
  return 0;
}

static int query_result_rows(LanceDBQueryResult* result, size_t* rows_out) {
  struct FFI_ArrowArray** arrays = NULL;
  struct FFI_ArrowSchema* schema = NULL;
  size_t count = 0;
  char* error_message = NULL;
  LanceDBError status = lancedb_query_result_to_arrow(
      result, &arrays, &schema, &count, &error_message);
  if (status != LANCEDB_SUCCESS || error_message != NULL) {
    lancedb_free_string(error_message);
    lancedb_free_arrow_arrays(arrays, count);
    lancedb_free_arrow_schema(schema);
    return fail("reading the C17 phrase query result failed");
  }

  size_t rows = 0;
  for (size_t i = 0; i < count; i++) {
    const struct ArrowArray* batch = (const struct ArrowArray*)arrays[i];
    rows += (size_t)batch->length;
  }
  lancedb_free_arrow_arrays(arrays, count);
  lancedb_free_arrow_schema(schema);
  *rows_out = rows;
  return 0;
}

static int execute_query_rows(LanceDBQuery* query, size_t* rows_out) {
  LanceDBQueryResult* result = NULL;
  char* error_message = NULL;
  const LanceDBError status = lancedb_query_execute_with_status(
      query, &result, &error_message);
  if (status != LANCEDB_SUCCESS || result == NULL || error_message != NULL) {
    lancedb_free_string(error_message);
    lancedb_query_result_free(result);
    return fail("executing the C17 phrase query failed");
  }
  return query_result_rows(result, rows_out);
}

static int run_fts_query_cases(LanceDBConnection* connection) {
  LanceDBTable* table = NULL;
  int result = 0;
  char* error_message = NULL;
  LanceDBFtsQuery* fts_query = NULL;
  LanceDBFtsQuery* alpha = NULL;
  LanceDBFtsQuery* gamma = NULL;
  LanceDBFtsQuery* beta = NULL;
  LanceDBVectorQuery* typed = NULL;
  LanceDBQuery* first = NULL;
  LanceDBQuery* second = NULL;
  size_t rows = 0;

  if (create_text_table(connection, "phrase_query_test", &table) != 0) {
    result = 1;
    goto cleanup;
  }
  if (create_phrase_fts_index(table) != 0) {
    result = 1;
    goto cleanup;
  }

  /* The constructor copies its inputs. Attach the same handle to two builders,
   * free it, then execute both to prove the setters cloned it. */
  char phrase_text[] = "alpha beta";
  if (lancedb_fts_query_new_phrase(
          phrase_text, "text", 0, &fts_query, &error_message) != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL) {
    result = fail("creating the C17 phrase query failed");
    goto cleanup;
  }
  phrase_text[0] = 'z';

  first = lancedb_query_new(table);
  second = lancedb_query_new(table);
  if (first == NULL || second == NULL) {
    result = fail("creating C17 phrase builders failed");
    goto cleanup;
  }
  if (lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL ||
      lancedb_query_full_text_search_query(second, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 phrase query to both builders failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;

  if (execute_query_rows(first, &rows) != 0 || rows != 1) {
    first = NULL;
    result = fail("the first C17 phrase builder did not copy the phrase text");
    goto cleanup;
  }
  first = NULL;
  if (execute_query_rows(second, &rows) != 0 || rows != 1) {
    second = NULL;
    result = fail("the second C17 phrase builder did not copy the phrase text");
    goto cleanup;
  }
  second = NULL;

  /* A failed setter must leave the previous phrase in place. The phrase
   * matches no row, while a plain scan of the two-row table returns both. */
  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_fts_query_new_phrase(
          "missing", "text", 0, &fts_query, &error_message) != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("setting the C17 preservation phrase failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;

  error_message = NULL;
  if (lancedb_query_full_text_search_query(first, NULL, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      error_message == NULL) {
    result = fail("a NULL C17 phrase handle must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;

  if (execute_query_rows(first, &rows) != 0 || rows != 0) {
    first = NULL;
    result = fail("a failed phrase setter changed the previous builder setting");
    goto cleanup;
  }
  first = NULL;

  /* Invalid constructors clear the output handle and return INVALID_ARGUMENT. */
  const char invalid_utf8[] = "\xff";
  fts_query = NULL;
  if (lancedb_fts_query_new_phrase(
          "alpha beta", "text", 0, &fts_query, &error_message) != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL) {
    result = fail("creating the C17 invalid-input sentinel failed");
    goto cleanup;
  }
  LanceDBFtsQuery* valid = fts_query;
  if (lancedb_fts_query_new_phrase(
          NULL, "text", 0, &fts_query, &error_message) != LANCEDB_INVALID_ARGUMENT ||
      fts_query != NULL || error_message == NULL) {
    result = fail("a NULL C17 phrase text must be rejected and clear the output");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;
  lancedb_fts_query_free(valid);

  fts_query = NULL;
  if (lancedb_fts_query_new_phrase(
          invalid_utf8, "text", 0, &fts_query, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      fts_query != NULL || error_message == NULL) {
    result = fail("invalid UTF-8 C17 phrase text must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;

  fts_query = NULL;
  if (lancedb_fts_query_new_phrase(
          "alpha beta", invalid_utf8, 0, &fts_query, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      fts_query != NULL || error_message == NULL) {
    result = fail("invalid UTF-8 C17 phrase column must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;

  lancedb_fts_query_free(NULL);

  /* A structured Match query uses the SDK's OR default when options is NULL.
   * The two rows share no terms, so OR matches both and AND matches none. */
  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_fts_query_new_match(
          "alpha gamma", "text", NULL, &fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 default Match query failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 2) {
    first = NULL;
    result = fail("the C17 default Match query did not use OR");
    goto cleanup;
  }
  first = NULL;

  LanceDBFtsMatchOptions match_options = lancedb_fts_match_options_default();
  if (match_options.fuzziness != 0 || match_options.boost != 1.0f ||
      match_options.max_expansions != 50 ||
      match_options.term_operator != LANCEDB_FTS_OPERATOR_OR ||
      match_options.prefix_length != 0) {
    result = fail("the C17 Match option defaults changed");
    goto cleanup;
  }

  match_options.term_operator = LANCEDB_FTS_OPERATOR_AND;
  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_fts_query_new_match(
          "alpha gamma", "text", &match_options, &fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 AND Match query failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 0) {
    first = NULL;
    result = fail("the C17 AND Match query did not require every term");
    goto cleanup;
  }
  first = NULL;

  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_fts_query_new_match(
          "alpha beta", "text", &match_options, &fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 matching AND query failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 1) {
    first = NULL;
    result = fail("the C17 matching AND query returned the wrong row count");
    goto cleanup;
  }
  first = NULL;

  /* Explicit distance 1 matches a typo that the default exact Match rejects. */
  match_options = lancedb_fts_match_options_default();
  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_fts_query_new_match(
          "alpa", "text", &match_options, &fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 exact Match query failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 0) {
    first = NULL;
    result = fail("the C17 exact Match query matched a typo");
    goto cleanup;
  }
  first = NULL;

  match_options.fuzziness = 1;
  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_fts_query_new_match(
          "alpa", "text", &match_options, &fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 fuzzy Match query failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 1) {
    first = NULL;
    result = fail("the C17 fuzzy Match query did not match the typo");
    goto cleanup;
  }
  first = NULL;

  /* Match copies its inputs. Mutating the source strings after construction
   * and freeing the handle after both setters must not change either query. */
  char match_text[] = "alpha";
  char match_column[] = "text";
  match_options = lancedb_fts_match_options_default();
  if (lancedb_fts_query_new_match(
          match_text, match_column, &match_options, &fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL) {
    result = fail("creating the C17 copied Match query failed");
    goto cleanup;
  }
  match_text[0] = 'z';
  match_column[0] = 'x';

  first = lancedb_query_new(table);
  second = lancedb_query_new(table);
  if (first == NULL || second == NULL) {
    result = fail("creating the C17 copied Match builders failed");
    goto cleanup;
  }
  if (lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL ||
      lancedb_query_full_text_search_query(second, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 copied Match query failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;

  if (execute_query_rows(first, &rows) != 0 || rows != 1) {
    first = NULL;
    result = fail("the first C17 Match builder did not copy its inputs");
    goto cleanup;
  }
  first = NULL;
  if (execute_query_rows(second, &rows) != 0 || rows != 1) {
    second = NULL;
    result = fail("the second C17 Match builder did not copy its inputs");
    goto cleanup;
  }
  second = NULL;

  /* Column selection replaces a leaf's column. The "missing" column never
   * resolves, so the successful execution proves the setter ran. */
  if (lancedb_fts_query_new_match(
          "alpha", "missing", NULL, &fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL) {
    result = fail("creating the C17 column-selection Match failed");
    goto cleanup;
  }
  char selected_column[] = "text";
  const char* selected_columns[] = {selected_column};
  if (lancedb_fts_query_with_columns(
          fts_query, selected_columns, 1, &error_message) != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("selecting the C17 Match column failed");
    goto cleanup;
  }
  /* The setter copies the names, so this must not change the query. */
  selected_column[0] = 'x';
  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 column-selection Match failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 1) {
    first = NULL;
    result = fail("the C17 selected Match column returned the wrong row count");
    goto cleanup;
  }
  first = NULL;

  /* The candidate limit is separate from the query result limit and belongs to
   * the search wrapper, not to the query tree. Zero stops the FTS collector,
   * and builders copy the wrapper when they are attached. */
  if (lancedb_fts_query_new_match(
          "alpha", "text", NULL, &fts_query, &error_message) != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL ||
      lancedb_fts_query_limit(fts_query, 0, &error_message) != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("setting the C17 zero FTS candidate limit failed");
    goto cleanup;
  }
  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 zero-limit Match failed");
    goto cleanup;
  }
  if (lancedb_fts_query_limit(fts_query, -1, &error_message) != LANCEDB_SUCCESS ||
      error_message != NULL ||
      lancedb_fts_query_unset_limit(fts_query, &error_message) != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("updating the C17 negative and unset candidate limits failed");
    goto cleanup;
  }
  second = lancedb_query_new(table);
  if (second == NULL ||
      lancedb_query_full_text_search_query(second, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 reset-limit Match failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 0) {
    first = NULL;
    result = fail("the C17 zero FTS candidate limit returned rows");
    goto cleanup;
  }
  first = NULL;
  if (execute_query_rows(second, &rows) != 0 || rows != 1) {
    second = NULL;
    result = fail("unsetting the C17 FTS candidate limit did not restore the match");
    goto cleanup;
  }
  second = NULL;

  /* A Phrase accepts exactly one selected column. The rejected rewrite leaves
   * the previous phrase in place and still matches the first row. */
  if (lancedb_fts_query_new_phrase(
          "alpha beta", "text", 0, &fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL) {
    result = fail("creating the C17 atomic Phrase failed");
    goto cleanup;
  }
  {
    const char* phrase_columns[] = {"text", "text"};
    if (lancedb_fts_query_with_columns(
            fts_query, phrase_columns, 2, &error_message)
            != LANCEDB_INVALID_INPUT ||
        error_message == NULL) {
      result = fail("a C17 Phrase with two selected columns must be rejected");
      goto cleanup;
    }
    lancedb_free_string(error_message);
    error_message = NULL;
  }
  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 atomic Phrase failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 1) {
    first = NULL;
    result = fail("a failed C17 column rewrite changed the previous Phrase");
    goto cleanup;
  }
  first = NULL;

  /* Representation errors leave the handle usable. */
  if (lancedb_fts_query_new_match(
          "alpha", "text", NULL, &fts_query, &error_message) != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL) {
    result = fail("creating the C17 column-error sentinel failed");
    goto cleanup;
  }
  if (lancedb_fts_query_with_columns(fts_query, NULL, 1, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      error_message == NULL) {
    result = fail("a NULL C17 column array with a count must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;
  {
    const char* null_columns[] = {"text", NULL};
    if (lancedb_fts_query_with_columns(
            fts_query, null_columns, 2, &error_message)
            != LANCEDB_INVALID_ARGUMENT ||
        error_message == NULL) {
      result = fail("a NULL C17 column entry must be rejected");
      goto cleanup;
    }
    lancedb_free_string(error_message);
    error_message = NULL;
  }
  {
    const char invalid_column[] = "\xff";
    const char* invalid_columns[] = {invalid_column};
    if (lancedb_fts_query_with_columns(
            fts_query, invalid_columns, 1, &error_message)
            != LANCEDB_INVALID_ARGUMENT ||
        error_message == NULL) {
      result = fail("invalid UTF-8 C17 column names must be rejected");
      goto cleanup;
    }
    lancedb_free_string(error_message);
    error_message = NULL;
  }
  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 column-error sentinel failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 1) {
    first = NULL;
    result = fail("a rejected C17 column rewrite changed the previous Match");
    goto cleanup;
  }
  first = NULL;

  /* Every new entry rejects a NULL handle. */
  {
    const char* null_handle_columns[] = {"text"};
    if (lancedb_fts_query_with_columns(
            NULL, null_handle_columns, 1, &error_message)
            != LANCEDB_INVALID_ARGUMENT ||
        error_message == NULL) {
      result = fail("a NULL C17 column-selection handle must be rejected");
      goto cleanup;
    }
    lancedb_free_string(error_message);
    error_message = NULL;
  }
  if (lancedb_fts_query_limit(NULL, 1, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      error_message == NULL) {
    result = fail("a NULL C17 candidate-limit handle must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;
  if (lancedb_fts_query_unset_limit(NULL, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      error_message == NULL) {
    result = fail("a NULL C17 candidate-limit reset handle must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;

  /* Invalid representation values are rejected at construction. */
  match_options = lancedb_fts_match_options_default();
  match_options.fuzziness = -2;
  fts_query = NULL;
  error_message = NULL;
  if (lancedb_fts_query_new_match(
          "alpha", "text", &match_options, &fts_query, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      fts_query != NULL || error_message == NULL) {
    result = fail("an out-of-range C17 Match fuzziness must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;

  match_options.fuzziness = 0;
  match_options.term_operator = (LanceDBFtsOperator)2;
  if (lancedb_fts_query_new_match(
          "alpha", "text", &match_options, &fts_query, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      fts_query != NULL || error_message == NULL) {
    result = fail("an out-of-range C17 Match operator must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;

  match_options.term_operator = LANCEDB_FTS_OPERATOR_OR;
  match_options.fuzziness = 4294967296LL;
  if (lancedb_fts_query_new_match(
          "alpha", "text", &match_options, &fts_query, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      fts_query != NULL || error_message == NULL) {
    result = fail("an unrepresentable C17 Match fuzziness must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;

  /* Boolean composition borrows its clause handles and copies each child query
   * node, so the children can be freed before the parent is attached. MUST
   * alpha gates membership to the alpha row, SHOULD beta is optional beside
   * it, and MUST_NOT gamma removes the row that names gamma. */
  if (lancedb_fts_query_new_match(
          "alpha", "text", NULL, &alpha, &error_message) != LANCEDB_SUCCESS ||
      alpha == NULL || error_message != NULL ||
      lancedb_fts_query_new_match(
          "gamma", "text", NULL, &gamma, &error_message) != LANCEDB_SUCCESS ||
      gamma == NULL || error_message != NULL ||
      lancedb_fts_query_new_match(
          "beta", "text", NULL, &beta, &error_message) != LANCEDB_SUCCESS ||
      beta == NULL || error_message != NULL) {
    result = fail("creating the C17 Boolean child matches failed");
    goto cleanup;
  }

  const LanceDBFtsClause boolean_clauses[] = {
      {.query = alpha, .occur = LANCEDB_FTS_OCCUR_MUST},
      {.query = beta, .occur = LANCEDB_FTS_OCCUR_SHOULD},
      {.query = gamma, .occur = LANCEDB_FTS_OCCUR_MUST_NOT}};
  if (lancedb_fts_query_new_boolean(
          boolean_clauses, 3, &fts_query, &error_message) != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL) {
    result = fail("creating the C17 Boolean query failed");
    goto cleanup;
  }
  lancedb_fts_query_free(alpha);
  alpha = NULL;
  lancedb_fts_query_free(gamma);
  gamma = NULL;
  lancedb_fts_query_free(beta);
  beta = NULL;

  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 Boolean query failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 1) {
    first = NULL;
    result = fail("the C17 Boolean query returned the wrong row count");
    goto cleanup;
  }
  first = NULL;

  /* Boost requires both legs; a NULL multiplier uses the SDK default. The
   * positive leg gates membership to the alpha row even though the negative
   * beta leg also matches it to demote its score. */
  if (lancedb_fts_query_new_match(
          "alpha", "text", NULL, &alpha, &error_message) != LANCEDB_SUCCESS ||
      alpha == NULL || error_message != NULL ||
      lancedb_fts_query_new_match(
          "beta", "text", NULL, &beta, &error_message) != LANCEDB_SUCCESS ||
      beta == NULL || error_message != NULL ||
      lancedb_fts_query_new_boost(
          alpha, beta, NULL, &fts_query, &error_message) != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL) {
    result = fail("creating the C17 default Boost query failed");
    goto cleanup;
  }
  lancedb_fts_query_free(alpha);
  alpha = NULL;
  lancedb_fts_query_free(beta);
  beta = NULL;

  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 Boost query failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 1) {
    first = NULL;
    result = fail("the C17 Boost positive leg did not drive membership");
    goto cleanup;
  }
  first = NULL;

  /* MultiMatch copies the shared text, ordered columns and boosts, so the
   * caller can release all three after construction. One handle serves two
   * builders and is freed before either executes. */
  char multi_text[] = "alpha";
  const char* multi_columns[] = {"text", "text"};
  float multi_boosts[] = {1.0F, 2.0F};
  LanceDBFtsMultiMatchOptions multi_options =
      lancedb_fts_multi_match_options_default();
  multi_options.boosts = multi_boosts;
  multi_options.num_boosts = 2;
  multi_options.term_operator = LANCEDB_FTS_OPERATOR_OR;
  if (lancedb_fts_query_new_multi_match(
          multi_text, multi_columns, 2, &multi_options, &fts_query,
          &error_message) != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL) {
    result = fail("creating the C17 MultiMatch query failed");
    goto cleanup;
  }
  multi_text[0] = 'z';
  multi_columns[0] = "missing";
  /* A borrowed boost array would now make planning fail. The finite negative
   * value makes the successful executions prove the constructor copied it. */
  multi_boosts[0] = -1.0F;

  first = lancedb_query_new(table);
  second = lancedb_query_new(table);
  if (first == NULL || second == NULL) {
    result = fail("creating C17 MultiMatch builders failed");
    goto cleanup;
  }
  if (lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL ||
      lancedb_query_full_text_search_query(second, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 MultiMatch query to both builders failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  if (execute_query_rows(first, &rows) != 0 || rows != 1) {
    first = NULL;
    result = fail("the first C17 MultiMatch builder did not copy its inputs");
    goto cleanup;
  }
  first = NULL;
  if (execute_query_rows(second, &rows) != 0 || rows != 1) {
    second = NULL;
    result = fail("the second C17 MultiMatch builder did not copy its inputs");
    goto cleanup;
  }
  second = NULL;

  /* A NULL column array with a nonzero count is rejected as representation,
   * and the output stays NULL. */
  if (lancedb_fts_query_new_multi_match(
          "alpha", NULL, 1, NULL, &fts_query, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      fts_query != NULL || error_message == NULL) {
    result = fail("a NULL C17 MultiMatch column array must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;

  /* An empty Boolean constructs but the SDK rejects it when planned: the
   * query has no leaf for granularity resolution. */
  if (lancedb_fts_query_new_boolean(
          NULL, 0, &fts_query, &error_message) != LANCEDB_SUCCESS ||
      fts_query == NULL || error_message != NULL) {
    result = fail("creating the C17 empty Boolean failed");
    goto cleanup;
  }
  first = lancedb_query_new(table);
  if (first == NULL ||
      lancedb_query_full_text_search_query(first, fts_query, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("attaching the C17 empty Boolean failed");
    goto cleanup;
  }
  lancedb_fts_query_free(fts_query);
  fts_query = NULL;
  {
    LanceDBQueryResult* failed_result = NULL;
    error_message = NULL;
    if (lancedb_query_execute_with_status(first, &failed_result, &error_message)
            != LANCEDB_INVALID_INPUT ||
        failed_result != NULL || error_message == NULL) {
      first = NULL;
      lancedb_free_string(error_message);
      lancedb_query_result_free(failed_result);
      result = fail("the C17 empty Boolean must fail with INVALID_INPUT");
      goto cleanup;
    }
    first = NULL;
    lancedb_free_string(error_message);
    error_message = NULL;
  }

  /* Invalid representation values are rejected at construction, clear the
   * output handle, and leave the borrowed child usable. */
  if (lancedb_fts_query_new_match(
          "alpha", "text", NULL, &alpha, &error_message) != LANCEDB_SUCCESS ||
      alpha == NULL || error_message != NULL) {
    result = fail("creating the C17 invalid-input sentinel failed");
    goto cleanup;
  }
  {
    const LanceDBFtsClause invalid_clause = {
        .query = alpha, .occur = (LanceDBFtsOccur)3};
    if (lancedb_fts_query_new_boolean(
            &invalid_clause, 1, &fts_query, &error_message)
            != LANCEDB_INVALID_ARGUMENT ||
        fts_query != NULL || error_message == NULL) {
      result = fail("an out-of-range C17 Boolean occurrence must be rejected");
      goto cleanup;
    }
    lancedb_free_string(error_message);
    error_message = NULL;
  }
  {
    const LanceDBFtsClause null_clause = {
        .query = NULL, .occur = LANCEDB_FTS_OCCUR_MUST};
    if (lancedb_fts_query_new_boolean(
            &null_clause, 1, &fts_query, &error_message)
            != LANCEDB_INVALID_ARGUMENT ||
        fts_query != NULL || error_message == NULL) {
      result = fail("a NULL C17 Boolean child must be rejected");
      goto cleanup;
    }
    lancedb_free_string(error_message);
    error_message = NULL;
  }
  if (lancedb_fts_query_new_boolean(
          NULL, 1, &fts_query, &error_message) != LANCEDB_INVALID_ARGUMENT ||
      fts_query != NULL || error_message == NULL) {
    result = fail("a NULL C17 Boolean clause array must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;
  if (lancedb_fts_query_new_boost(
          NULL, alpha, NULL, &fts_query, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      fts_query != NULL || error_message == NULL) {
    result = fail("a NULL C17 Boost positive must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;
  if (lancedb_fts_query_new_boost(
          alpha, NULL, NULL, &fts_query, &error_message)
          != LANCEDB_INVALID_ARGUMENT ||
      fts_query != NULL || error_message == NULL) {
    result = fail("a NULL C17 Boost negative must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;

  {
    const LanceDBFtsClause clause = {
        .query = alpha, .occur = LANCEDB_FTS_OCCUR_MUST};
    if (lancedb_fts_query_new_boolean(
            &clause, 1, &fts_query, &error_message) != LANCEDB_SUCCESS ||
        fts_query == NULL || error_message != NULL) {
      result = fail("reusing the C17 child after rejected constructors failed");
      goto cleanup;
    }
    lancedb_fts_query_free(fts_query);
    fts_query = NULL;
  }
  lancedb_fts_query_free(alpha);
  alpha = NULL;

  /* Typed query vectors are borrowed for the constructor and add call and
   * copied before those calls return. The phrase table has no vector column,
   * so this checks the ABI and ownership path without executing the query. */
  const float first_vector[] = {1.0f, 2.0f, 3.0f, 4.0f,
                                5.0f, 6.0f, 7.0f, 8.0f};
  const double second_vector[] = {8.0, 7.0, 6.0, 5.0, 4.0, 3.0, 2.0, 1.0};
  const uint16_t third_vector[] = {0x3c00, 0x4000, 0x4200, 0x4400,
                                   0x4500, 0x4600, 0x4700, 0x4800};
  const LanceDBQueryVector typed_vectors[] = {
      {.kind = LANCEDB_QUERY_VECTOR_F32,
       .data = first_vector,
       .dimension = sizeof(first_vector) / sizeof(first_vector[0])},
      {.kind = LANCEDB_QUERY_VECTOR_F64,
       .data = second_vector,
       .dimension = sizeof(second_vector) / sizeof(second_vector[0])}};
  const LanceDBQueryVector third = {
      .kind = LANCEDB_QUERY_VECTOR_F16,
      .data = third_vector,
      .dimension = sizeof(third_vector) / sizeof(third_vector[0])};
  typed = lancedb_vector_query_new_typed(table, typed_vectors, 2);
  if (typed == NULL) {
    result = fail("creating the C17 typed vector query failed");
    goto cleanup;
  }
  if (lancedb_vector_query_add_query_vector(typed, &third, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("adding the C17 typed vector failed");
    goto cleanup;
  }

  const LanceDBQueryVector invalid_vector = {
      .kind = LANCEDB_QUERY_VECTOR_F32, .data = NULL, .dimension = 8};
  if (lancedb_vector_query_add_query_vector(
          typed, &invalid_vector, &error_message) != LANCEDB_INVALID_ARGUMENT ||
      error_message == NULL) {
    result = fail("a typed vector without data must be rejected");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;
  lancedb_vector_query_free(typed);
  typed = NULL;

  if (lancedb_vector_query_new_typed(table, typed_vectors, 0) != NULL) {
    result = fail("a typed constructor without vectors must return NULL");
    goto cleanup;
  }

cleanup:
  lancedb_free_string(error_message);
  lancedb_fts_query_free(fts_query);
  lancedb_fts_query_free(alpha);
  lancedb_fts_query_free(gamma);
  lancedb_fts_query_free(beta);
  lancedb_vector_query_free(typed);
  lancedb_query_free(first);
  lancedb_query_free(second);
  if (table != NULL) {
    lancedb_table_free(table);
    char* drop_error = NULL;
    const LanceDBError drop_status = lancedb_connection_drop_table(
        connection, "phrase_query_test", NULL, &drop_error);
    if (result == 0 && (drop_status != LANCEDB_SUCCESS || drop_error != NULL)) {
      result = fail("dropping the C17 phrase table failed");
    }
    lancedb_free_string(drop_error);
  }
  return result;
}

/* Build a four-row int32 table. The rows are deliberately not in sorted order
 * so an ordering check cannot pass by accident. */
static int create_order_by_table(
    LanceDBConnection* connection, const char* table_name, LanceDBTable** table_out) {
  static const int32_t values[] = {3, 1, 4, 2};
  struct ArrowSchema id_schema = {
      .format = "i",
      .name = "id",
      .metadata = NULL,
      .flags = 0,
      .n_children = 0,
      .children = NULL,
      .dictionary = NULL,
      .release = release_arrow_schema,
      .private_data = NULL,
  };
  struct ArrowSchema* fields[] = {&id_schema};
  struct ArrowSchema schema = {
      .format = "+s",
      .name = "",
      .metadata = NULL,
      .flags = 0,
      .n_children = 1,
      .children = fields,
      .dictionary = NULL,
      .release = release_arrow_schema,
      .private_data = NULL,
  };

  const void* id_buffers[] = {NULL, values};
  struct ArrowArray id_array = {
      .length = 4,
      .null_count = 0,
      .offset = 0,
      .n_buffers = 2,
      .n_children = 0,
      .buffers = id_buffers,
      .children = NULL,
      .dictionary = NULL,
      .release = release_arrow_array,
      .private_data = NULL,
  };
  struct ArrowArray* children[] = {&id_array};
  const void* struct_buffers[] = {NULL};
  struct ArrowArray batch = {
      .length = 4,
      .null_count = 0,
      .offset = 0,
      .n_buffers = 1,
      .n_children = 1,
      .buffers = struct_buffers,
      .children = children,
      .dictionary = NULL,
      .release = release_arrow_array,
      .private_data = NULL,
  };

  LanceDBRecordBatchReader* reader = NULL;
  char* error_message = NULL;
  LanceDBError status = lancedb_record_batch_reader_from_arrow(
      (const FFI_ArrowArray*)&batch, (const FFI_ArrowSchema*)&schema,
      &reader, &error_message);
  if (status != LANCEDB_SUCCESS || reader == NULL || error_message != NULL) {
    lancedb_free_string(error_message);
    lancedb_record_batch_reader_free(reader);
    return fail("creating the C17 ordering table reader failed");
  }

  status = lancedb_table_create(connection, table_name,
                                (const FFI_ArrowSchema*)&schema, reader,
                                table_out, &error_message);
  if (status != LANCEDB_SUCCESS || *table_out == NULL || error_message != NULL) {
    lancedb_free_string(error_message);
    if (*table_out != NULL) {
      lancedb_table_free(*table_out);
      *table_out = NULL;
    }
    return fail("creating the C17 ordering table failed");
  }
  return 0;
}

/* Execute a configured query and copy its streamed int32 id column into ids. */
static int execute_order_by_ids(
    LanceDBQuery* query, int32_t* ids, size_t capacity, size_t* count_out) {
  LanceDBQueryResult* result = NULL;
  struct ArrowArrayStream stream = {0};
  struct ArrowSchema schema = {0};
  struct ArrowArray batch = {0};
  char* error_message = NULL;
  int rc = 0;
  size_t count = 0;
  LanceDBError status = lancedb_query_execute_with_status(query, &result, &error_message);
  if (status != LANCEDB_SUCCESS || result == NULL || error_message != NULL) {
    rc = fail("executing the C17 ordering query failed");
    goto cleanup;
  }

  /* A rejected output pointer leaves the result available for a retry. */
  status = lancedb_query_result_to_arrow_stream(result, NULL, &error_message);
  if (status != LANCEDB_INVALID_ARGUMENT || error_message == NULL) {
    rc = fail("the C17 stream export must reject a NULL output pointer");
    goto cleanup;
  }
  lancedb_free_string(error_message);
  error_message = NULL;
  status = lancedb_query_result_to_arrow_stream(result, &stream, &error_message);
  if (status == LANCEDB_SUCCESS) {
    result = NULL;
  }
  if (status != LANCEDB_SUCCESS || error_message != NULL || stream.release == NULL ||
      stream.get_schema == NULL || stream.get_next == NULL) {
    rc = fail("exporting the C17 ordering result as a stream failed");
    goto cleanup;
  }
  if (stream.get_schema(&stream, &schema) != 0 || schema.release == NULL ||
      schema.n_children != 1 || strcmp(schema.children[0]->format, "i") != 0) {
    rc = fail("the C17 ordering stream has an unexpected schema");
    goto cleanup;
  }

  for (;;) {
    if (stream.get_next(&stream, &batch) != 0) {
      rc = fail("reading a C17 ordering batch failed");
      goto cleanup;
    }
    if (batch.release == NULL) {
      break;
    }
    if (batch.n_children != 1 || batch.children[0]->n_buffers < 2) {
      rc = fail("the C17 ordering batch has an unexpected shape");
      goto cleanup;
    }
    const struct ArrowArray* id_array = batch.children[0];
    const int32_t* values = (const int32_t*)id_array->buffers[1];
    for (int64_t row = 0; row < id_array->length; row++) {
      if (count >= capacity) {
        rc = fail("the C17 ordering result exceeded the test buffer");
        goto cleanup;
      }
      ids[count++] = values[id_array->offset + row];
    }
    batch.release(&batch);
  }
  *count_out = count;

cleanup:
  if (stream.release != NULL) {
    stream.release(&stream);
  }
  if (schema.release != NULL) {
    schema.release(&schema);
  }
  if (batch.release != NULL) {
    batch.release(&batch);
  }
  lancedb_free_string(error_message);
  lancedb_query_result_free(result);
  return rc;
}

static LanceDBQuery* make_order_by_query(
    LanceDBTable* table, size_t limit, size_t offset, char** error_message) {
  LanceDBQuery* query = lancedb_query_new(table);
  if (query == NULL) {
    return NULL;
  }
  const char* columns[] = {"id"};
  if (lancedb_query_select(query, columns, 1, error_message) != LANCEDB_SUCCESS ||
      lancedb_query_limit(query, limit, error_message) != LANCEDB_SUCCESS ||
      lancedb_query_offset(query, offset, error_message) != LANCEDB_SUCCESS) {
    lancedb_query_free(query);
    return NULL;
  }
  return query;
}

static int run_order_by_cases(LanceDBConnection* connection) {
  char table_name[64];
  const int table_name_len = snprintf(
      table_name, sizeof(table_name), "order_by_c17_test_%lld", (long long)time(NULL));
  if (table_name_len < 0 || (size_t)table_name_len >= sizeof(table_name)) {
    return fail("the C17 ordering table name does not fit its buffer");
  }

  LanceDBTable* table = NULL;
  LanceDBQuery* query = NULL;
  LanceDBVectorQuery* vector_query = NULL;
  int result = 0;
  char* error_message = NULL;
  if (create_order_by_table(connection, table_name, &table) != 0) {
    return 1;
  }

  LanceDBColumnOrdering descending[] = {{"id", /*ascending=*/0, /*nulls_first=*/0}};
  int32_t ids[8];
  size_t count = 0;

  // One valid plain call exercises the C ABI and a real ordered result. The
  // C++ suites own rejection, reset and multi-column coverage.
  query = make_order_by_query(table, 2, 1, &error_message);
  if (query == NULL || error_message != NULL) {
    result = fail("creating the C17 descending ordering query failed");
    goto cleanup;
  }
  if (lancedb_query_order_by(query, descending, 1, &error_message) != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("setting the C17 descending ordering failed");
    goto cleanup;
  }
  if (execute_order_by_ids(query, ids, 8, &count) != 0) {
    query = NULL;
    result = 1;
    goto cleanup;
  }
  query = NULL;
  if (count != 2 || ids[0] != 3 || ids[1] != 2) {
    result = fail("the C17 descending ordering returned the wrong rows");
    goto cleanup;
  }

  // The vector setter only stores the ordering here; its C ABI and argument
  // handling are the same code path that the C++ vector fixture executes.
  float query_vector[] = {0.0f};
  vector_query = lancedb_vector_query_new(table, query_vector, 1);
  if (vector_query == NULL) {
    result = fail("creating the C17 ordering vector query failed");
    goto cleanup;
  }
  if (lancedb_vector_query_order_by(vector_query, descending, 1, &error_message)
          != LANCEDB_SUCCESS ||
      error_message != NULL) {
    result = fail("setting the C17 vector ordering failed");
    goto cleanup;
  }
  lancedb_vector_query_free(vector_query);
  vector_query = NULL;

cleanup:
  lancedb_query_free(query);
  lancedb_vector_query_free(vector_query);
  lancedb_free_string(error_message);
  if (table != NULL) {
    lancedb_table_free(table);
    char* drop_error = NULL;
    const LanceDBError drop_status =
        lancedb_connection_drop_table(connection, table_name, NULL, &drop_error);
    if (result == 0 && (drop_status != LANCEDB_SUCCESS || drop_error != NULL)) {
      result = fail("dropping the C17 ordering table failed");
    }
    lancedb_free_string(drop_error);
  }
  return result;
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s <temporary-database-path>\n", argv[0]);
    return 2;
  }

  const char* uri = argv[1];

  const char* runtime_version = lancedb_version();
  if (runtime_version == NULL || runtime_version[0] == '\0') {
    return fail("lancedb_version() must return a non-empty string");
  }
  if (strcmp(runtime_version, LANCEDB_VERSION_STRING) != 0) {
    fprintf(stderr, "header version %s does not match runtime version %s\n",
            LANCEDB_VERSION_STRING, runtime_version);
    return fail("the public header and runtime library report different versions");
  }
  const char* version_core = LANCEDB_VERSION_CORE;
  const size_t version_core_length = strlen(version_core);
  if (strncmp(runtime_version, version_core, version_core_length) != 0 ||
      (runtime_version[version_core_length] != '\0' &&
       runtime_version[version_core_length] != '-' &&
       runtime_version[version_core_length] != '+')) {
    return fail("the version macros do not match the runtime version string");
  }

  if (lancedb_connect(NULL) != NULL) {
    return fail("lancedb_connect(NULL) must return NULL");
  }

  LanceDBConnectBuilder* builder = lancedb_connect(uri);
  if (builder == NULL) {
    return fail("lancedb_connect() must return a builder");
  }

  char* error_message = NULL;
  LanceDBConnection* connection = NULL;
  LanceDBError status = LANCEDB_SUCCESS;

  /* The branch diff and cherry-pick entry points clear their outputs before
   * validating arguments, and the free functions accept NULL. */
  LanceDBBranchDiff branch_diff_storage;
  LanceDBBranchDiff* branch_diff = &branch_diff_storage;
  status = lancedb_table_diff_branch(NULL, "branch", &branch_diff,
                                     &error_message);
  if (status != LANCEDB_INVALID_ARGUMENT || branch_diff != NULL ||
      error_message == NULL) {
    lancedb_free_string(error_message);
    return fail("diff_branch must clear its output on invalid arguments");
  }
  lancedb_free_string(error_message);
  error_message = NULL;
  lancedb_free_branch_diff(NULL);

  LanceDBCherryPickResult cherry_pick_storage;
  LanceDBCherryPickResult* cherry_pick = &cherry_pick_storage;
  status = lancedb_table_cherry_pick(NULL, "branch", 1, &cherry_pick,
                                     &error_message);
  if (status != LANCEDB_INVALID_ARGUMENT || cherry_pick != NULL ||
      error_message == NULL) {
    lancedb_free_string(error_message);
    return fail("cherry_pick must clear its output on invalid arguments");
  }
  lancedb_free_string(error_message);
  error_message = NULL;
  lancedb_free_cherry_pick_result(NULL);

  status = lancedb_connect_builder_execute(builder, &connection, &error_message);
  if (status != LANCEDB_SUCCESS || connection == NULL) {
    fprintf(stderr, "connecting to %s failed: %s\n", uri,
            error_message != NULL ? error_message : "no error message");
    lancedb_free_string(error_message);
    return 1;
  }

  const char* connected_uri = lancedb_connection_uri(connection);
  if (connected_uri == NULL || strcmp(connected_uri, uri) != 0) {
    lancedb_connection_free(connection);
    return fail("the connection must expose the requested URI");
  }

  LanceDBReadConsistency consistency = {0};
  status = lancedb_connection_read_consistency(connection, &consistency, &error_message);
  if (status != LANCEDB_SUCCESS) {
    fprintf(stderr, "reading consistency failed: %s\n",
            error_message != NULL ? error_message : "no error message");
    lancedb_free_string(error_message);
    lancedb_connection_free(connection);
    return 1;
  }
  if (consistency.kind != LANCEDB_READ_CONSISTENCY_MANUAL ||
      consistency.interval_ms != 0) {
    lancedb_connection_free(connection);
    return fail("a connection without an interval must report manual consistency");
  }

  char** names = NULL;
  size_t count = 0;
  status =
      lancedb_connection_table_names(connection, &names, &count, &error_message);
  if (status != LANCEDB_SUCCESS) {
    fprintf(stderr, "listing tables failed: %s\n",
            error_message != NULL ? error_message : "no error message");
    lancedb_free_string(error_message);
    lancedb_connection_free(connection);
    return 1;
  }
  if (count != 0 || names != NULL) {
    lancedb_free_table_names(names, count);
    lancedb_connection_free(connection);
    return fail("a new database must not contain tables");
  }

  lancedb_free_table_names(names, count);
  lancedb_connection_free(connection);

  builder = lancedb_connect(uri);
  if (builder == NULL) {
    return fail("lancedb_connect() must return a builder");
  }
  builder = lancedb_connect_builder_api_key(builder, "ignored");
  builder = lancedb_connect_builder_region(builder, "ignored");
  builder = lancedb_connect_builder_host_override(builder, "http://127.0.0.1:1");
  builder = lancedb_connect_builder_sql_host_override(builder, "http://127.0.0.1:2");
  builder = lancedb_connect_builder_namespace_client_property(builder, "ignored", "value");
  builder = lancedb_connect_builder_manifest_enabled(builder, false);
  builder = lancedb_connect_builder_read_consistency_interval_ms(builder, 0);

  const char* client_header_keys[] = {"x-lancedb-c17-consumer"};
  const char* client_header_values[] = {"forwarded"};
  const uint16_t retry_statuses[] = {429, 503};
  LanceDBClientConfig client_config = {0};
  client_config.set_fields = LANCEDB_CLIENT_CONFIG_RETRIES |
                             LANCEDB_CLIENT_CONFIG_READ_TIMEOUT |
                             LANCEDB_CLIENT_CONFIG_RETRY_STATUSES |
                             LANCEDB_CLIENT_CONFIG_TLS_ASSERT_HOSTNAME;
  client_config.retries = 2;
  client_config.read_timeout_ms = 1000;
  client_config.retry_statuses = retry_statuses;
  client_config.retry_status_count = 2;
  client_config.tls_assert_hostname = 1;
  client_config.extra_header_keys = client_header_keys;
  client_config.extra_header_values = client_header_values;
  client_config.extra_header_count = 1;
  builder = lancedb_connect_builder_client_config(builder, &client_config);
  if (builder == NULL) {
    return fail("the client configuration setter must return a builder");
  }
  if (lancedb_connect_builder_client_config(NULL, &client_config) != NULL) {
    return fail("the client configuration setter must reject a NULL builder");
  }

  connection = NULL;
  status = lancedb_connect_builder_execute(builder, &connection, &error_message);
  if (status != LANCEDB_SUCCESS || connection == NULL) {
    fprintf(stderr, "connecting with settings failed: %s\n",
            error_message != NULL ? error_message : "no error message");
    lancedb_free_string(error_message);
    return 1;
  }

  consistency.kind = LANCEDB_READ_CONSISTENCY_MANUAL;
  consistency.interval_ms = 1;
  status = lancedb_connection_read_consistency(connection, &consistency, &error_message);
  if (status != LANCEDB_SUCCESS) {
    fprintf(stderr, "reading configured consistency failed: %s\n",
            error_message != NULL ? error_message : "no error message");
    lancedb_free_string(error_message);
    lancedb_connection_free(connection);
    return 1;
  }
  if (consistency.kind != LANCEDB_READ_CONSISTENCY_STRONG ||
      consistency.interval_ms != 0) {
    lancedb_connection_free(connection);
    return fail("an explicit zero interval must report strong consistency");
  }

  if (run_scalar_index_case(connection) != 0 || run_fts_query_cases(connection) != 0) {
    lancedb_connection_free(connection);
    return 1;
  }

  if (run_order_by_cases(connection) != 0) {
    lancedb_connection_free(connection);
    return 1;
  }

  lancedb_connection_free(connection);

  /* A direct directory namespace connection uses the same C connection
   * entry points and needs no URI-specific setup. */
  char namespace_root[4096];
  const int namespace_root_len = snprintf(
      namespace_root, sizeof(namespace_root), "%s-namespace", uri);
  if (namespace_root_len < 0 ||
      (size_t)namespace_root_len >= sizeof(namespace_root)) {
    return fail("the namespace root path does not fit the C17 buffer");
  }

  const char* namespace_keys[] = {"root"};
  const char* namespace_values[] = {namespace_root};
  LanceDBConnectNamespaceBuilder* namespace_builder =
      lancedb_connect_namespace("dir", namespace_keys, namespace_values, 1);
  if (namespace_builder == NULL) {
    return fail("lancedb_connect_namespace() must return a builder");
  }
  namespace_builder = lancedb_connect_namespace_builder_storage_option(
      namespace_builder, "client_retry_timeout", "10");
  namespace_builder = lancedb_connect_namespace_builder_namespace_client_property(
      namespace_builder, "manifest_enabled", "true");
  namespace_builder = lancedb_connect_namespace_builder_read_consistency_interval_ms(
      namespace_builder, 0);
  namespace_builder = lancedb_connect_namespace_builder_pushdown_operation(
      namespace_builder, LANCEDB_NAMESPACE_PUSHDOWN_QUERY_TABLE);
  if (namespace_builder == NULL) {
    return fail("the namespace builder setters must return a builder");
  }

  connection = NULL;
  status =
      lancedb_connect_namespace_builder_execute(namespace_builder, &connection, &error_message);
  if (status != LANCEDB_SUCCESS || connection == NULL) {
    fprintf(stderr, "connecting to the dir namespace failed: %s\n",
            error_message != NULL ? error_message : "no error message");
    lancedb_free_string(error_message);
    return 1;
  }

  connected_uri = lancedb_connection_uri(connection);
  if (connected_uri == NULL || strcmp(connected_uri, "namespace://dir") != 0) {
    lancedb_connection_free(connection);
    return fail("the namespace connection must expose namespace://dir");
  }

  consistency.kind = LANCEDB_READ_CONSISTENCY_MANUAL;
  consistency.interval_ms = 1;
  status = lancedb_connection_read_consistency(connection, &consistency, &error_message);
  if (status != LANCEDB_SUCCESS) {
    fprintf(stderr, "reading namespace consistency failed: %s\n",
            error_message != NULL ? error_message : "no error message");
    lancedb_free_string(error_message);
    lancedb_connection_free(connection);
    return 1;
  }
  if (consistency.kind != LANCEDB_READ_CONSISTENCY_STRONG ||
      consistency.interval_ms != 0) {
    lancedb_connection_free(connection);
    return fail("an explicit zero namespace interval must report strong consistency");
  }

  names = NULL;
  count = 0;
  status =
      lancedb_connection_table_names(connection, &names, &count, &error_message);
  if (status != LANCEDB_SUCCESS) {
    fprintf(stderr, "listing namespace tables failed: %s\n",
            error_message != NULL ? error_message : "no error message");
    lancedb_free_string(error_message);
    lancedb_connection_free(connection);
    return 1;
  }
  if (count != 0 || names != NULL) {
    lancedb_free_table_names(names, count);
    lancedb_connection_free(connection);
    return fail("a new dir namespace must not contain tables");
  }

  lancedb_free_table_names(names, count);
  lancedb_connection_free(connection);

  printf("C17 consumer: OK (version %s)\n", runtime_version);
  return 0;
}
