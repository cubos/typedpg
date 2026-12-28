/*
 * timezone.h — the time zones csrc/pg/timezone.c makes.
 */
#ifndef TYPEDPG_TIMEZONE_H
#define TYPEDPG_TIMEZONE_H

#include "pgtime.h"

/* Whether `tz`'s offsets are known, not only that it exists. */
bool		typedpg_has_offsets(const pg_tz *tz);

/*
 * date_in(), time_in() and timestamp_in() compute the offset of the zone a
 * literal is in and drop it: while they run, any offset does.
 */
extern bool typedpg_offsets_discarded;

/* `tz`, "unavailable" unless its offsets are known. */
const pg_tz *typedpg_need_offsets(const pg_tz *tz);

/* Whether some zone may give this abbreviation (in upper case) an offset the
 * default timezone_abbreviations don't. */
bool		typedpg_may_be_zone_abbrev(const char *abbrev);

/* A zone nothing is known of. */
pg_tz	   *typedpg_unknown_zone(void);
bool		typedpg_is_unknown_zone(const pg_tz *tz);

/* What `SET TimeZone` to `value` loads, as check_timezone() reads it. */
pg_tz	   *typedpg_session_zone(const char *value);

/* Set datetime.c's table of abbreviations, once. */
void		typedpg_init_abbrevs(void);

#endif							/* TYPEDPG_TIMEZONE_H */
