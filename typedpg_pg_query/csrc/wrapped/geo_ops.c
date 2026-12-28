/*
 * geo_ops.c — PostgreSQL's geo_ops.c, unmodified, calling a hypot() that only
 * answers where every libm agrees: they differ in the last bit of the others.
 * build.rs compiles this file in place of the imported one.
 */
#include "postgres.h"

#include <math.h>

extern void typedpg_unavailable(const char *name);

/* A distance along an axis is exact. */
static double
certain_hypot(double x, double y)
{
	if (x != 0 && y != 0 && isfinite(x) && isfinite(y))
		typedpg_unavailable("the libm's hypot");
	return hypot(x, y);
}

#define hypot certain_hypot

#include "../../postgres/src/backend/utils/adt/geo_ops.c"
