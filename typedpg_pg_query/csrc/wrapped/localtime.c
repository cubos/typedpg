/*
 * localtime.c — PostgreSQL's localtime.c, unmodified, its functions guarded:
 * csrc/pg/timezone.c hands out zones it knows the name of but not the
 * offsets, and what asks one for an offset is "unavailable".  build.rs
 * compiles this file in place of the imported one.
 */
#include "postgres.h"

#define pg_localtime known_localtime
#define pg_next_dst_boundary known_next_dst_boundary
#define pg_interpret_timezone_abbrev known_interpret_timezone_abbrev
#define pg_timezone_abbrev_is_known known_timezone_abbrev_is_known
#define pg_get_timezone_offset known_get_timezone_offset
#define pg_get_timezone_name known_get_timezone_name

#include "../../postgres/src/timezone/localtime.c"

#undef pg_localtime
#undef pg_next_dst_boundary
#undef pg_interpret_timezone_abbrev
#undef pg_timezone_abbrev_is_known
#undef pg_get_timezone_offset
#undef pg_get_timezone_name

#include "timezone.h"

extern void typedpg_unavailable(const char *name);

struct pg_tm *
pg_localtime(const pg_time_t *timep, const pg_tz *tz)
{
	tz = typedpg_need_offsets(tz);
	return known_localtime(timep, tz);
}

int
pg_next_dst_boundary(const pg_time_t *timep, long int *before_gmtoff,
					 int *before_isdst, pg_time_t *boundary,
					 long int *after_gmtoff, int *after_isdst, const pg_tz *tz)
{
	tz = typedpg_need_offsets(tz);
	return known_next_dst_boundary(timep, before_gmtoff, before_isdst, boundary,
								   after_gmtoff, after_isdst, tz);
}

bool
pg_interpret_timezone_abbrev(const char *abbrev, const pg_time_t *timep,
							 long int *gmtoff, int *isdst, const pg_tz *tz)
{
	tz = typedpg_need_offsets(tz);
	return known_interpret_timezone_abbrev(abbrev, timep, gmtoff, isdst, tz);
}

bool
pg_timezone_abbrev_is_known(const char *abbrev, bool *isfixed,
							long int *gmtoff, int *isdst, const pg_tz *tz)
{
	/* What no zone has ever used isn't an abbreviation of this one either. */
	if (!typedpg_has_offsets(tz))
	{
		if (typedpg_may_be_zone_abbrev(abbrev))
			typedpg_unavailable("the time zone database");
		return false;
	}
	return known_timezone_abbrev_is_known(abbrev, isfixed, gmtoff, isdst, tz);
}

bool
pg_get_timezone_offset(const pg_tz *tz, long int *gmtoff)
{
	/* A zone known by name has had more than one offset. */
	if (!typedpg_has_offsets(tz) && !typedpg_is_unknown_zone(tz))
		return false;
	tz = typedpg_need_offsets(tz);
	return known_get_timezone_offset(tz, gmtoff);
}

const char *
pg_get_timezone_name(pg_tz *tz)
{
	/* The zone nothing declares has a name, which isn't known here. */
	if (typedpg_is_unknown_zone(tz))
		typedpg_unavailable("the time zone database");
	return known_get_timezone_name(tz);
}
