/*
 * timezone.c — time zones without a time zone database.
 *
 * pgtz.c looks a zone up in the machine's tz files, which differ from the
 * server's.  Here a zone whose rules are in its name is known in full: the
 * names of UTC, Etc/GMT+N, and POSIX specifications with a single offset
 * (what pg_tzset_offset() and a numeric zone make).  A place, whose offset has
 * a history, is only known to exist: what asks for its offset
 * (csrc/wrapped/localtime.c) is "unavailable", which an evaluation reports as
 * unknown.  So is a name not every system installs.  Any other name is no
 * zone.
 */
#include "postgres.h"

#include "datatype/timestamp.h"
#include "fmgr.h"
#include "pgtime.h"
#include "utils/builtins.h"
#include "utils/datetime.h"
#include "utils/fmgrprotos.h"
#include "utils/guc.h"
#include "utils/timestamp.h"

#include <ctype.h>
#include <math.h>
#include <stdlib.h>

#include "../../postgres/src/timezone/pgtz.h"
#include "timezone.h"
#include "timezone_data.h"

extern void typedpg_unavailable(const char *name);

pg_tz	   *session_timezone = NULL;

typedef struct Zone
{
	struct Zone *next;
	char		name[TZ_STRLEN_MAX + 1];
	pg_tz		tz;
} Zone;

/* Every zone asked for, for the life of the process: datetime.c keeps
 * pointers to them. */
static Zone *zones = NULL;

/* localtime.c's tzload(): there are no files. */
int
pg_open_tzfile(const char *name, char *canonname)
{
	return -1;
}

static int
compare_names(const void *a, const void *b)
{
	return strcmp(a, *(const char *const *) b);
}

static bool
is_among(const char *name, const char *const *names, int count)
{
	return bsearch(name, names, count, sizeof(char *), compare_names) != NULL;
}

/* A zone made without rules has no type of local time. */
bool
typedpg_has_offsets(const pg_tz *tz)
{
	return tz->state.typecnt > 0;
}

bool		typedpg_offsets_discarded = false;

const pg_tz *
typedpg_need_offsets(const pg_tz *tz)
{
	if (typedpg_has_offsets(tz))
		return tz;
	if (!typedpg_offsets_discarded)
		typedpg_unavailable("the time zone database");
	return pg_tzset("UTC");
}

bool
typedpg_may_be_zone_abbrev(const char *abbrev)
{
	/*
	 * A zone with no letters for a time names it by its offset ("-03",
	 * "+0530": tzdata's %z), and typedpg_zone_abbrevs has the letters only.
	 */
	if ((abbrev[0] == '+' || abbrev[0] == '-') &&
		isdigit((unsigned char) abbrev[1]))
		return true;
	if (!is_among(abbrev, typedpg_zone_abbrevs, typedpg_zone_abbrevs_count))
		return false;
	/* Any offset does, when the server's own table has one. */
	if (typedpg_offsets_discarded)
		for (int i = 0; i < typedpg_default_abbrevs_count; i++)
			if (pg_strcasecmp(typedpg_default_abbrevs[i].abbrev, abbrev) == 0)
				return false;
	return true;
}

static pg_tz unknown_zone;

pg_tz *
typedpg_unknown_zone(void)
{
	return &unknown_zone;
}

bool
typedpg_is_unknown_zone(const pg_tz *tz)
{
	return tz == &unknown_zone;
}

/* The specification of the zone of one offset named `name` (in upper case),
 * or NULL. */
static const char *
zone_spec(const char *name, char *buf, size_t size)
{
	static const char *const utc[] = {"UTC", "UCT", "UNIVERSAL", "ZULU"};
	static const char *const gmt[] = {"GMT", "GMT0", "GMT+0", "GMT-0", "GREENWICH"};
	bool		etc = strncmp(name, "ETC/", 4) == 0;
	const char *rest = etc ? name + 4 : name;

	for (size_t i = 0; i < lengthof(utc); i++)
		if (strcmp(rest, utc[i]) == 0)
			return "UTC0";
	for (size_t i = 0; i < lengthof(gmt); i++)
		if (strcmp(rest, gmt[i]) == 0)
			return "GMT0";
	if (etc)
	{
		int			hours;

		/* Etc/GMT-14 to Etc/GMT+12, POSIX's sign: west is positive. */
		if (strncmp(rest, "GMT", 3) != 0 || (rest[3] != '+' && rest[3] != '-') ||
			rest[4] < '1' || rest[4] > '9' || strlen(rest) > 6 ||
			(rest[5] != '\0' && !isdigit((unsigned char) rest[5])))
			return NULL;
		hours = atoi(rest + 4);
		if (hours > (rest[3] == '+' ? 12 : 14))
			return NULL;
		snprintf(buf, size, "<%c%02d>%c%d", rest[3] == '+' ? '-' : '+', hours,
				 rest[3], hours);
		return buf;
	}
	return NULL;
}

/* pg_tzset(), `uncertain` set when the server may know the zone or not. */
static pg_tz *
find_zone(const char *tzname, bool *uncertain)
{
	char		name[TZ_STRLEN_MAX + 1];
	char		buf[32];
	const char *spec;
	bool		known;
	Zone	   *zone;
	size_t		len = strlen(tzname);

	if (len > TZ_STRLEN_MAX)
		return NULL;
	for (size_t i = 0; i <= len; i++)
		name[i] = pg_toupper((unsigned char) tzname[i]);
	for (zone = zones; zone; zone = zone->next)
		if (strcmp(zone->name, name) == 0)
			return &zone->tz;

	spec = zone_spec(name, buf, sizeof(buf));
	known = spec == NULL && is_among(name, typedpg_zones, typedpg_zones_count);
	/* (LOCALTIME, POSIXRULES and the copies in posix/ and right/ are the host's.) */
	if (!known && spec == NULL &&
		(is_among(name, typedpg_zone_links, typedpg_zone_links_count) ||
		 strcmp(name, "LOCALTIME") == 0 || strcmp(name, "POSIXRULES") == 0 ||
		 strncmp(name, "POSIX/", 6) == 0 || strncmp(name, "RIGHT/", 6) == 0))
	{
		*uncertain = true;
		return NULL;
	}
	zone = calloc(1, sizeof(Zone));
	if (zone == NULL)
		typedpg_unavailable("memory for a time zone");
	if (!known)
	{
		if (name[0] == ':' || !tzparse(spec ? spec : name, &zone->tz.state, false))
		{
			free(zone);
			return NULL;
		}
		/* A daylight saving time without rules has the host's. */
		if (zone->tz.state.typecnt != 1)
			memset(&zone->tz.state, 0, sizeof(zone->tz.state));
	}
	strcpy(zone->name, name);
	strcpy(zone->tz.TZname, name);
	zone->next = zones;
	zones = zone;
	return &zone->tz;
}

pg_tz *
pg_tzset(const char *tzname)
{
	bool		uncertain = false;
	pg_tz	   *zone = find_zone(tzname, &uncertain);

	if (uncertain)
		typedpg_unavailable("the time zone database");
	return zone;
}

/* The zone `gmtoffset` seconds west of UTC, named as pgtz.c names it. */
pg_tz *
pg_tzset_offset(long gmtoffset)
{
	long		offset = labs(gmtoffset);
	char		digits[32];
	char		tzname[80];
	int			n;

	n = snprintf(digits, sizeof(digits), "%02ld", offset / SECS_PER_HOUR);
	offset %= SECS_PER_HOUR;
	if (offset != 0)
		n += snprintf(digits + n, sizeof(digits) - n, ":%02ld", offset / SECS_PER_MINUTE);
	offset %= SECS_PER_MINUTE;
	if (offset != 0)
		snprintf(digits + n, sizeof(digits) - n, ":%02ld", offset);
	snprintf(tzname, sizeof(tzname), gmtoffset > 0 ? "<-%s>+%s" : "<+%s>-%s",
			 digits, digits);
	return pg_tzset(tzname);
}

/* The offset `INTERVAL '...'` gives, as check_timezone() reads it. */
static pg_tz *
interval_zone(const char *value)
{
	size_t		len;
	Interval   *interval;

	while (isspace((unsigned char) *value))
		value++;
	len = strlen(value);
	if (len < 2 || value[0] != '\'' || strchr(value + 1, '\'') != value + len - 1)
		return NULL;
	interval = DatumGetIntervalP(DirectFunctionCall3(interval_in,
													 CStringGetDatum(pnstrdup(value + 1, len - 2)),
													 ObjectIdGetDatum(InvalidOid),
													 Int32GetDatum(-1)));
	if (interval->month != 0 || interval->day != 0)
		return NULL;
	return pg_tzset_offset(-(interval->time / USECS_PER_SEC));
}

pg_tz *
typedpg_session_zone(const char *value)
{
	char	   *end;
	double		hours = strtod(value, &end);
	bool		uncertain = false;
	pg_tz	   *zone;

	if (pg_strncasecmp(value, "interval", 8) == 0)
		zone = interval_zone(value + 8);
	else if (end != value && *end == '\0')
		/* From SQL's sign convention to POSIX's. */
		zone = fabs(hours) < 168 ? pg_tzset_offset((long) (-hours * SECS_PER_HOUR)) : NULL;
	else
		zone = find_zone(value, &uncertain);
	return zone ? zone : &unknown_zone;
}

/* What ConvertTimeZoneAbbrevs() allocates the table with. */
void *
guc_malloc(int elevel, size_t size)
{
	return malloc(size);
}

void
typedpg_init_abbrevs(void)
{
	static bool done = false;
	TimeZoneAbbrevTable *table;

	if (done)
		return;
	table = ConvertTimeZoneAbbrevs(typedpg_default_abbrevs,
								   typedpg_default_abbrevs_count);
	if (table == NULL)
		typedpg_unavailable("memory for the time zone abbreviations");
	InstallTimeZoneAbbrevs(table);
	done = true;
}
