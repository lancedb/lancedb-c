LanceDB C API Documentation
===========================

Welcome to the LanceDB C API documentation. This library provides C bindings for LanceDB,
a developer-friendly, serverless vector database for AI applications.

.. toctree::
   :maxdepth: 2
   :caption: Contents:

   api/index
   versioning
   ownership
   threading
   cloud-storage

Overview
--------

The LanceDB C API provides a complete interface to LanceDB functionality including:

- Database connections and configuration
- Table creation and management
- Data insertion and querying
- Vector similarity search
- Index creation and management
- Cloud storage and native feature flags

Cloud storage and native feature flags are covered in :doc:`cloud-storage`.

Quick Start
-----------

The smallest C17 program includes only ``lancedb.h``. The repository's
``examples/hello.c`` connects to a local database and prints the runtime
version:

.. literalinclude:: ../examples/hello.c
   :language: c
   :linenos:

Build it against an installed source package (a current source install
provides a ``lancedb.pc`` file):

.. code-block:: bash

   lancedb_libdir="$(pkg-config --variable=libdir lancedb)"
   cc -std=c17 -Wall -Wextra -Werror -pedantic examples/hello.c \
     $(pkg-config --cflags --libs lancedb) \
     -Wl,-rpath,"$lancedb_libdir" -o hello

Prebuilt release archives do not contain a pkg-config file or a CMake package
config. Use their ``include/`` and ``lib/`` directories with ``-I`` and
``-L`` as shown in the `repository README
<https://github.com/lancedb/lancedb-c#install-a-prebuilt-package>`_. See the
same README for source build and installation commands.

Creating a table with Arrow C++
-------------------------------

The program below uses Arrow C++ to build one record batch, exports it through
the Arrow C Data interface, and adds it to a new table. It is a complete C++20
translation unit; compile it with the same compiler and Arrow installation used
to build the examples. Link it against both the installed ``lancedb::lancedb``
target and Arrow C++ (for example, ``pkg-config --libs arrow``). The lancedb
package does not carry the Arrow C++ link dependencies. Use the same runtime
loader setup as the Quick Start.

.. code-block:: cpp

   #include <lancedb.h>

   #include <arrow/api.h>
   #include <arrow/c/bridge.h>

   #include <cstdio>
   #include <memory>

   namespace {

   void print_error(const char* step, LanceDBError code,
                    const char* error_message) {
     std::fprintf(stderr, "%s: %s\n", step,
                  error_message != nullptr ? error_message
                                           : lancedb_error_to_message(code));
   }

   }  // namespace

   int main() {
     LanceDBConnectBuilder* builder = lancedb_connect("./my_database");
     if (builder == nullptr) {
       std::fprintf(stderr, "failed to create a connection builder\n");
       return 1;
     }

     LanceDBConnection* db = nullptr;
     char* error_message = nullptr;
     LanceDBError result =
         lancedb_connect_builder_execute(builder, &db, &error_message);
     if (result != LANCEDB_SUCCESS) {
       print_error("connect", result, error_message);
       lancedb_free_string(error_message);
       return 1;
     }

     auto id_field = arrow::field("id", arrow::int32());
     auto vector_field = arrow::field(
         "vector", arrow::fixed_size_list(arrow::float32(), 128));
     auto schema = arrow::schema({id_field, vector_field});

     arrow::Int32Builder id_builder;
     arrow::FixedSizeListBuilder vector_builder(
         arrow::default_memory_pool(),
         std::make_unique<arrow::FloatBuilder>(), 128);
     for (int i = 0; i < 100; ++i) {
       id_builder.Append(i).ok();
       auto* values =
           static_cast<arrow::FloatBuilder*>(vector_builder.value_builder());
       for (int j = 0; j < 128; ++j) {
         values->Append(static_cast<float>(i) * 0.1f +
                        static_cast<float>(j)).ok();
       }
       vector_builder.Append().ok();
     }

     std::shared_ptr<arrow::Array> id_array;
     std::shared_ptr<arrow::Array> vector_array;
     id_builder.Finish(&id_array).ok();
     vector_builder.Finish(&vector_array).ok();
     auto batch = arrow::RecordBatch::Make(
         schema, 100, {id_array, vector_array});

     struct ArrowArray c_array{};
     struct ArrowSchema c_schema{};
     const auto export_status =
         arrow::ExportRecordBatch(*batch, &c_array, &c_schema);
     if (!export_status.ok()) {
       std::fprintf(stderr, "failed to export Arrow record batch: %s\n",
                    export_status.ToString().c_str());
       if (c_array.release != nullptr) {
         c_array.release(&c_array);
       }
       if (c_schema.release != nullptr) {
         c_schema.release(&c_schema);
       }
       lancedb_connection_free(db);
       return 1;
     }

     LanceDBRecordBatchReader* reader = nullptr;
     result = lancedb_record_batch_reader_from_arrow(
         reinterpret_cast<FFI_ArrowArray*>(&c_array),
         reinterpret_cast<FFI_ArrowSchema*>(&c_schema), &reader,
         &error_message);
     if (result != LANCEDB_SUCCESS) {
       // This schema comes from Arrow C++, so the C API accepts it and owns
       // c_array once this call starts converting the batch. Do not release
       // c_array again, and do not continue with the null reader.
       print_error("import record batch", result, error_message);
       lancedb_free_string(error_message);
       if (c_schema.release != nullptr) {
         c_schema.release(&c_schema);
       }
       lancedb_connection_free(db);
       return 1;
     }

     LanceDBTable* table = nullptr;
     result = lancedb_table_create(
         db, "my_vectors", reinterpret_cast<FFI_ArrowSchema*>(&c_schema),
         nullptr, &table, &error_message);
     if (c_schema.release != nullptr) {
       c_schema.release(&c_schema);
     }
     if (result != LANCEDB_SUCCESS) {
       print_error("create table", result, error_message);
       lancedb_free_string(error_message);
       lancedb_record_batch_reader_free(reader);
       lancedb_connection_free(db);
       return 1;
     }

     result = lancedb_table_add(table, reader, &error_message);
     reader = nullptr;  // add consumes a non-NULL reader on every path
     if (result != LANCEDB_SUCCESS) {
       print_error("add rows", result, error_message);
       lancedb_free_string(error_message);
       lancedb_table_free(table);
       lancedb_connection_free(db);
       return 1;
     }

     std::printf("table has %llu rows\n", lancedb_table_count_rows(table));
     lancedb_table_free(table);
     lancedb_connection_free(db);
     return 0;
   }

The reader import splits ownership at schema import. If the schema import fails,
``c_array`` is still caller-owned and must be released. Once the schema imports,
the C API owns the array and a later batch-conversion failure still consumes it.
The schema itself is only read and remains caller-owned. The example creates an
empty table first and then calls ``lancedb_table_add()``, whose non-NULL reader
is consumed on every path after its null check. Creating the table with a reader
instead is also supported; its ownership split is documented in
:doc:`ownership`.

Waiting for an index
--------------------

An index becomes usable when its build commits, and a remote build may continue after
the request returns. ``lancedb_table_wait_for_index()`` blocks until every index named by
the caller reports no unindexed rows, so a process does not have to guess how long the
build takes:

.. code-block:: c

   const char* index_names[] = {"data_idx"};
   char* error_message = NULL;
   const LanceDBError result = lancedb_table_wait_for_index(
       table, index_names, 1, 30 * 1000, &error_message);
   if (result == LANCEDB_TIMEOUT) {
       fprintf(stderr, "the index is not fully built yet\n");
   } else if (result != LANCEDB_SUCCESS) {
       fprintf(stderr, "Error: %s\n", error_message);
   }
   lancedb_free_string(error_message);

Free the optional message after either branch; ``lancedb_free_string()`` accepts
NULL. The budget is a polling budget in milliseconds and must be greater than zero: the SDK
starts a polling round while less than that much time has elapsed, sleeping one second
between rounds, and caps the budget at two hours, rejecting a longer one with the maximum
it accepts. It is not a wall-clock bound: the listing and statistics requests of a round,
and the diagnostics of the last round, finish after the budget has run out, and the call
does not interrupt them. Only the named indices are waited for, and
``lancedb_table_list_indices()`` returns the names of all of them. Waiting does not build
or extend an index: an index built before new rows were added never becomes fully
indexed by waiting, so reindex it first with the index creation or optimization functions.
There is no cancellation.

Reindexing
----------

An index only covers the rows that existed when it was built. New rows are still
searched, but by a scan of the unindexed fragments, so the index needs to be brought up
to date as the table grows. ``lancedb_table_optimize_indices()`` does that, with a
``LanceDBOptimizeIndexOptions`` struct choosing how:

- ``LANCEDB_REINDEX_APPEND`` builds a small delta index over the new rows and leaves the
  existing segments alone. It is the cheap option to run after every batch of writes.
- ``LANCEDB_REINDEX_MERGE`` folds the new rows and the newest ``num_indices_to_merge``
  segments into one segment. A count above the number of segments merges them all, and
  ``-1`` behaves like ``LANCEDB_REINDEX_DEFAULT``. Every segment costs search latency, so
  merge once there are too many of them.
- ``LANCEDB_REINDEX_RETRAIN`` retrains a vector index on the current data and collapses
  it to a single segment. Use it when the data distribution has drifted away from the
  trained centroids. A scalar or full-text index has nothing to train, so for these
  indices it behaves like ``LANCEDB_REINDEX_DEFAULT``. To change the parameters of an
  index, or its type, use ``lancedb_table_create_*_index()`` with ``replace = 1`` instead.
- ``LANCEDB_REINDEX_DEFAULT`` leaves the choice to Lance, and is what
  ``lancedb_table_optimize(LANCEDB_OPTIMIZE_INDEX)`` does. The outcome depends on the
  index type:

  - In case of a vector index, a new delta segment is added, as with ``APPEND``,
    unless one of its partitions has grown too large or is too small.
    In that case the partition is split, or joined into its neighbours, and all the
    segments are merged into one.
  - A scalar or full-text index has the new rows merged into its newest segment, so its
    number of segments does not grow.

``index_names`` limits the work to some of the indices, and the transaction properties
are stored with the commit, for example to record the job that ran the reindex.

The properties are stored only if the optimization makes a commit, in that same commit. A
successful call that finds nothing to commit does not store them. The call does not report
whether it made a commit, and comparing ``lancedb_table_version()`` before and after it
does not tell either, since concurrent writers can also advance the version.

A reindex of a large table can take a long time. Setting ``progress_callback`` in the
options reports the stages of building the index as they start, advance and complete:

.. code-block:: c

   static void on_progress(LanceDBIndexProgressEvent event, const char* stage,
                           uint64_t value, const char* unit, void* user_data) {
       if (event == LANCEDB_INDEX_PROGRESS_STAGE_START) {
           printf("%s: started, %llu %s\n", stage, (unsigned long long)value, unit);
       } else if (event == LANCEDB_INDEX_PROGRESS_STAGE_COMPLETE) {
           printf("%s: completed\n", stage);
       }
   }

   options.progress_callback = on_progress;

The callback is called on the library's own threads, not on the thread that called
``lancedb_table_optimize_indices()``, possibly from several of them at the same time. It must be thread-safe, return quickly, and
must not call any LanceDB function. Do not hold a lock that the callback takes while
calling ``lancedb_table_optimize_indices()``. Progress is reported for vector
indices and for merging the segments of a full-text index. The names of the stages come
from Lance and may change between versions.

``lancedb_table_index_stats()`` provides the inputs for that decision:

- ``num_unindexed_rows`` above zero: run ``APPEND``.
- ``num_indices`` above a threshold: run ``MERGE``.

.. code-block:: c

   LanceDBIndexStats stats;
   lancedb_table_index_stats(table, "data_idx", &stats, NULL);

   LanceDBOptimizeIndexOptions options = lancedb_optimize_index_options_default();
   if (stats.num_indices > 8) {
       options.mode = LANCEDB_REINDEX_MERGE;
       options.num_indices_to_merge = (int)stats.num_indices; // merge all the segments
   } else if (stats.num_unindexed_rows > 0) {
       options.mode = LANCEDB_REINDEX_APPEND;
   }

   char* error_message = NULL;
   if (lancedb_table_optimize_indices(table, &options, &error_message) != LANCEDB_SUCCESS) {
       fprintf(stderr, "Error: %s\n", error_message);
       lancedb_free_string(error_message);
   }

Every call is blocking, and makes at most one commit. The options passed to one call do
not affect the next.
