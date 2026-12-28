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
#include "utils/formatting.h"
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
	 * same errors under any collation.  The other function that names the
	 * database's is jsonb's comparison: its callers only trust an "equal". */
	if (collid != C_COLLATION_OID && collid != DEFAULT_COLLATION_OID &&
		!typedpg_reading_literal())
		typedpg_unavailable("a collation other than C");
	return &c_locale;
}

/* formatting.c's, for the only collation there is here: ASCII letters. */
char *
str_tolower(const char *buff, size_t nbytes, Oid collid)
{
	char	   *result = pnstrdup(buff, nbytes);

	(void) pg_newlocale_from_collation(collid);
	for (char *p = result; *p; p++)
		*p = pg_ascii_tolower((unsigned char) *p);
	return result;
}

char *
str_toupper(const char *buff, size_t nbytes, Oid collid)
{
	char	   *result = pnstrdup(buff, nbytes);

	(void) pg_newlocale_from_collation(collid);
	for (char *p = result; *p; p++)
		*p = pg_ascii_toupper((unsigned char) *p);
	return result;
}
