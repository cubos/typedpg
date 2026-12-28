/*
 * timestamp.c — PostgreSQL's timestamp.c, unmodified, an interval scaled only
 * where rounding has no say: a server compiled with fused multiply-add (GCC's
 * default on aarch64) rounds a product added to something once, not twice.
 * build.rs compiles this file in place of the imported one.
 */
#include "postgres.h"

#include <math.h>

#include "fmgr.h"

extern void typedpg_unavailable(const char *name);

#define interval_mul known_interval_mul
#define mul_d_interval known_mul_d_interval
#define interval_div known_interval_div

#include "../../postgres/src/backend/utils/adt/timestamp.c"

#undef interval_mul
#undef mul_d_interval
#undef interval_div

/*
 * Months and days scaled to `month` and `day`: a fraction of them goes down to
 * the time, added to the time's own product, or quotient.
 */
static void
certain_scale(const Interval *span, float8 month, float8 day)
{
	if (span->time != 0 && (month != rint(month) || day != rint(day)))
		typedpg_unavailable("a fused multiply-add");
}

static bool
exact_product(int32 a, float8 b)
{
	return fma(a, b, -(a * b)) == 0;
}

Datum
interval_mul(PG_FUNCTION_ARGS)
{
	const Interval *span = PG_GETARG_INTERVAL_P(0);
	float8		factor = PG_GETARG_FLOAT8(1);

	if (isfinite(factor) && !INTERVAL_NOT_FINITE(span))
	{
		if (!exact_product(span->month, factor) || !exact_product(span->day, factor))
			typedpg_unavailable("a fused multiply-add");
		certain_scale(span, span->month * factor, span->day * factor);
	}
	return known_interval_mul(fcinfo);
}

Datum
mul_d_interval(PG_FUNCTION_ARGS)
{
	return DirectFunctionCall2(interval_mul, PG_GETARG_DATUM(1), PG_GETARG_DATUM(0));
}

Datum
interval_div(PG_FUNCTION_ARGS)
{
	const Interval *span = PG_GETARG_INTERVAL_P(0);
	float8		factor = PG_GETARG_FLOAT8(1);

	if (isfinite(factor) && factor != 0 && !INTERVAL_NOT_FINITE(span))
		certain_scale(span, span->month / factor, span->day / factor);
	return known_interval_div(fcinfo);
}
