/*
 * PostgreSQL's multirangetypes.c, and multirange_in() called with a function of
 * csrc/pg/parts.c in place of the range type's input function: what it keeps
 * between calls (MultirangeIOData) is a type of this file.
 */
#include "../../postgres/src/backend/utils/adt/multirangetypes.c"

#include "catalog/pg_type_d.h"
#include "utils/fmgroids.h"

#include "parts.h"

/* Read `literal`, giving `part` each of its ranges. */
void
typedpg_split_multirange(const char *literal, const FmgrInfo *part)
{
	FmgrInfo	flinfo;
	LOCAL_FCINFO(fcinfo, 3);
	MultirangeIOData *cache = palloc0(sizeof(MultirangeIOData));

	fmgr_info(F_MULTIRANGE_IN, &flinfo);
	cache->typcache = lookup_type_cache(INT4MULTIRANGEOID, TYPECACHE_MULTIRANGE_INFO);
	cache->typioproc = *part;
	cache->typioparam = INT4RANGEOID;
	flinfo.fn_extra = cache;

	InitFunctionCallInfoData(*fcinfo, &flinfo, 3, InvalidOid, NULL, NULL);
	fcinfo->args[0].value = CStringGetDatum(literal);
	fcinfo->args[0].isnull = false;
	fcinfo->args[1].value = ObjectIdGetDatum(INT4MULTIRANGEOID);
	fcinfo->args[1].isnull = false;
	fcinfo->args[2].value = Int32GetDatum(-1);
	fcinfo->args[2].isnull = false;
	FunctionCallInvoke(fcinfo);
}
