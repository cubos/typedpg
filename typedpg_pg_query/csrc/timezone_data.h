/*
 * timezone_data.h — what postgres/typedpg/timezone_data.c holds
 * (import/gen_timezones.py).  The names are sorted, in upper case.
 */
#ifndef TIMEZONE_DATA_H
#define TIMEZONE_DATA_H

#include "utils/tzparser.h"

/* The zones whose offset has a history. */
extern const char *const typedpg_zones[];
extern const int typedpg_zones_count;

/* Other names for zones, which not every system installs. */
extern const char *const typedpg_zone_links[];
extern const int typedpg_zone_links_count;

/* Every abbreviation a zone has used, but UTC and GMT. */
extern const char *const typedpg_zone_abbrevs[];
extern const int typedpg_zone_abbrevs_count;

/* The server's default timezone_abbreviations. */
extern struct tzEntry typedpg_default_abbrevs[];
extern const int typedpg_default_abbrevs_count;

#endif
