/*
 * cash.c — PostgreSQL's cash.c, unmodified, its input function telling
 * csrc/pg/eval.c which text it reads: what the locale has a say in depends on
 * it.  build.rs compiles this file in place of the imported one.
 */
#include "postgres.h"

#define cash_in known_cash_in

#include "../../postgres/src/backend/utils/adt/cash.c"

#undef cash_in

extern const char *typedpg_money_literal;

Datum
cash_in(PG_FUNCTION_ARGS)
{
	Datum		result;

	typedpg_money_literal = PG_GETARG_CSTRING(0);
	result = known_cash_in(fcinfo);
	typedpg_money_literal = NULL;
	return result;
}
