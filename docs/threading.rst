Threading and unwinding
=======================

The public C API does not define a general rule for sharing handles between
threads. This page records the cross-thread behavior that is currently
documented; do not share a handle or mutable input across threads unless the
function comment in ``include/lancedb.h`` explicitly permits it.

Blocking calls
--------------

Calls that perform I/O or query execution block the calling thread until the
operation returns or the SDK reports an error. ``lancedb_table_wait_for_index()``
blocks and polls for up to the requested budget; the budget is not a wall-clock
bound on the requests already in progress. See its comment for the exact
polling and timeout behavior.

The work itself runs on the library's own Tokio worker threads while the calling
thread waits. The caller's stack is not used for query planning or execution, so
the API can be called from threads, coroutines or fibers with small fixed-size
stacks. ``lancedb_runtime_configure()`` sets the worker count, the worker stack
size and the blocking-thread limit. Call it once, before the first database call.

Do not call the API from within a Tokio async context, such as a task running on
the library's own runtime. A rejected call to a function that returns
``LanceDBError`` is reported as ``LANCEDB_RUNTIME``. Functions without an error
channel return their failure value instead: ``lancedb_table_version()`` and
``lancedb_table_count_rows()`` return 0, ``lancedb_query_execute()`` and
``lancedb_vector_query_execute()`` return ``NULL``. Use their ``_with_status``
variants to get the error.

Record batch readers handed to the library may be consumed and released on a
worker thread, not only on the thread that produced them. This includes calls
that fail after taking ownership: ``lancedb_table_create()`` with an empty table
name returns ``LANCEDB_INVALID_TABLE_NAME`` and releases the reader on a worker.
Producers must tolerate release callbacks from another thread, which the Arrow C
data interface does not require by itself. Input ``ArrowSchema`` pointers are
read, not consumed, and remain owned by the caller.

Migrating from ``lancedb_run_on_stack()``
-----------------------------------------

``lancedb_run_on_stack()``, which ``v0.1.0`` provided, was removed. This breaks
source and binary compatibility, so C and C++ callers must recompile against the
new header. Code that used the function must:

- Remove the wrapper and call the API directly. LanceDB work no longer needs
  extra stack on the calling thread.
- Move any other work out of the callback and run it in the caller, in the same
  order. The wrapper ran its callback synchronously, so a result that was passed
  back through a context structure can be a plain local variable.
- Provide enough stack for that remaining work. The wrapper could also extend
  the stack for the caller's own code, and nothing does that now.

Arrow C Stream callbacks
------------------------

For an exported query stream, the caller invokes and serializes callbacks
outside Tokio async contexts. The schema export, each batch read, and the
release of the underlying query stream run synchronously through the library's
runtime bridge. SDK work runs on a worker while the calling thread waits.

For an imported stream, ``lancedb_record_batch_reader_from_arrow_stream()``
acquires the schema synchronously on the calling thread. Calls on one stream
are serialized. After the import, callbacks may run on SDK worker threads, and
release may run on a worker or on the thread that frees the reader. The schema
and each returned array are independently owned. Arrays may be released after
the stream or on a different thread. A producer must keep its private state
alive until release and must not assume that every callback runs on the thread
that called the import function.

Unwinding across the boundary
-----------------------------

A Rust panic inside work that runs on the library's worker threads is reported as
``LANCEDB_RUNTIME``. The exported C entry points are non-unwinding ``extern "C"``
functions, so a panic elsewhere, such as while arguments are converted on the
calling thread, still aborts the process when it reaches the FFI boundary. Do not
rely on panic recovery as an error-handling strategy.

Do not let a C++ exception or ``longjmp`` escape from a caller-provided callback;
catch exceptions in the callback body.
