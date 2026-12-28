/*
 * aset.c — PostgreSQL's aset.c, unmodified, with its malloc() and realloc()
 * charged to the evaluation in progress (csrc/pg/eval.c).  build.rs compiles
 * this file in place of the imported one.
 */
#include "postgres.h"

extern void *typedpg_malloc(size_t size);
extern void *typedpg_realloc(void *ptr, size_t size);

#define malloc(size) typedpg_malloc(size)
#define realloc(ptr, size) typedpg_realloc(ptr, size)

#include "../../postgres/src/backend/utils/mmgr/aset.c"
