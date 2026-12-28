/*
 * PostgreSQL's rangetypes.c, with its splitting of a range literal
 * (range_parse(), which is static) made available to csrc/pg/parts.c.
 */
#include "../../postgres/src/backend/utils/adt/rangetypes.c"

#include "parts.h"

/* The RANGE_* flags of `literal`, and the text of its bounds. */
char
typedpg_split_range(const char *literal, char **lower, char **upper)
{
	char		flags;

	range_parse(literal, &flags, lower, upper, NULL);
	return flags;
}
