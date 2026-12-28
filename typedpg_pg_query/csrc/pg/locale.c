/*
 * locale.c — collations, as far as evaluating a function needs them.
 *
 * Only C (and POSIX, the same rules) answers: what any other collation
 * says depends on the libc or ICU of the machine, so asking for one is
 * "unavailable", which an evaluation reports as unknown.  pg_locale.c is not
 * carried: it reads the environment.
 */
#include "postgres.h"

#include "catalog/pg_collation.h"
#include "utils/pg_locale.h"

extern void typedpg_unavailable(const char *name);
extern bool typedpg_reading_literal(void);

static struct pg_locale_struct c_locale = {
	.deterministic = true,
	.collate_is_c = true,
	.ctype_is_c = true,
};

pg_locale_t
pg_newlocale_from_collation(Oid collid)
{
	/* jsonpath's input function compiles a like_regex pattern, which has the
	 * same errors under any collation. */
	if (collid != C_COLLATION_OID && !typedpg_reading_literal())
		typedpg_unavailable("a collation other than C");
	return &c_locale;
}
