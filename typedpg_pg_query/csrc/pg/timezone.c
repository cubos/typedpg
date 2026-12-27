/*
 * timezone.c — time zones without a time zone database.
 *
 * pgtz.c looks a zone up in the machine's tz files, which differ from the
 * server's.  Only the zones whose rules are in their name are answered here:
 * the names of UTC, Etc/GMT+N, and POSIX specifications with a single offset
 * (what pg_tzset_offset() and a numeric zone make).  Any other zone — a
 * place, whose offset has a history, or a name the server may not know — is
 * "unavailable", which an evaluation reports as unknown.
 */
#include "postgres.h"

#include "datatype/timestamp.h"
#include "pgtime.h"

#include <ctype.h>
#include <stdlib.h>

#include "../../postgres/src/timezone/pgtz.h"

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

/* "ABC+3", "<+05:30>-05:30": an abbreviation and one offset, no DST rule. */
static bool
is_single_offset(const char *spec)
{
	const char *p = spec;

	if (*p == '<')
	{
		while (*p && *p != '>')
			p++;
		if (*p++ != '>')
			return false;
	}
	else
	{
		while (isalpha((unsigned char) *p))
			p++;
		if (p - spec < 3)
			return false;
	}
	if (*p == '+' || *p == '-')
		p++;
	if (!isdigit((unsigned char) *p))
		return false;
	while (isdigit((unsigned char) *p) || *p == ':')
		p++;
	return *p == '\0';
}

/* The specification of the zone named `name` (in upper case), or NULL. */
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
	return is_single_offset(name) ? name : NULL;
}

pg_tz *
pg_tzset(const char *tzname)
{
	char		name[TZ_STRLEN_MAX + 1];
	char		buf[32];
	const char *spec;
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
	if (spec == NULL)
		typedpg_unavailable("the time zone database");
	zone = calloc(1, sizeof(Zone));
	if (zone == NULL)
		typedpg_unavailable("memory for a time zone");
	if (!tzparse(spec, &zone->tz.state, false))
	{
		free(zone);
		return NULL;
	}
	strcpy(zone->name, name);
	strcpy(zone->tz.TZname, name);
	zone->next = zones;
	zones = zone;
	return &zone->tz;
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
