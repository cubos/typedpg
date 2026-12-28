/*
 * parts.c — splitting a container literal into its parts (parts.h).
 */
#include "postgres.h"

#include "catalog/pg_type_d.h"
#include "fmgr.h"
#include "lib/stringinfo.h"
#include "utils/array.h"
#include "utils/builtins.h"
#include "utils/fmgroids.h"
#include "utils/fmgrprotos.h"
#include "utils/rangetypes.h"

#include "parts.h"

static TypedpgParts *recording;
static int	parts_seen;
static bool parts_are_ranges;

static void
record_part(const char *text)
{
	if (text == NULL)
		appendStringInfoString(&recording->items, "n;");
	else
		appendStringInfo(&recording->items, "%zu:%s;", strlen(text), text);
	parts_seen++;
}

/*
 * The input function of an element: records its text.  It isn't strict, to be
 * given the NULLs too, as InputFunctionCall() does: a null pointer.  A range of a multirange reads as one that touches no
 * other.
 */
static Datum
part_in(PG_FUNCTION_ARGS)
{
	const char *text = PG_GETARG_CSTRING(0);

	record_part(text);
	if (text == NULL)
		PG_RETURN_NULL();
	if (parts_are_ranges)
	{
		char	   *range = psprintf("[%d,%d)", 2 * parts_seen, 2 * parts_seen + 1);

		return OidInputFunctionCall(F_RANGE_IN, range, INT4RANGEOID, -1);
	}
	return CStringGetTextDatum("");
}

static void
start(TypedpgParts *parts, FmgrInfo *part)
{
	recording = parts;
	parts_seen = 0;
	parts_are_ranges = false;
	MemSet(part, 0, sizeof(FmgrInfo));
	part->fn_addr = part_in;
	part->fn_oid = InvalidOid;
	part->fn_nargs = 3;
	part->fn_strict = false;
	part->fn_mcxt = CurrentMemoryContext;
}

void
typedpg_array_parts(const char *literal, char delim, TypedpgParts *parts)
{
	FmgrInfo	flinfo;
	LOCAL_FCINFO(fcinfo, 3);
	ArrayMetaState *meta = palloc0(sizeof(ArrayMetaState));
	ArrayType  *array;
	StringInfoData shape;

	fmgr_info(F_ARRAY_IN, &flinfo);
	meta->element_type = TEXTOID;
	meta->typlen = -1;
	meta->typbyval = false;
	meta->typalign = TYPALIGN_INT;
	meta->typdelim = delim;
	meta->typioparam = TEXTOID;
	meta->typiofunc = F_TEXTIN;
	start(parts, &meta->proc);
	flinfo.fn_extra = meta;

	InitFunctionCallInfoData(*fcinfo, &flinfo, 3, InvalidOid, NULL, NULL);
	fcinfo->args[0].value = CStringGetDatum(literal);
	fcinfo->args[0].isnull = false;
	fcinfo->args[1].value = ObjectIdGetDatum(TEXTOID);
	fcinfo->args[1].isnull = false;
	fcinfo->args[2].value = Int32GetDatum(-1);
	fcinfo->args[2].isnull = false;
	array = DatumGetArrayTypeP(FunctionCallInvoke(fcinfo));

	initStringInfo(&shape);
	for (int i = 0; i < ARR_NDIM(array); i++)
		appendStringInfo(&shape, "%s%d %d", i > 0 ? " " : "",
						 ARR_LBOUND(array)[i], ARR_DIMS(array)[i]);
	parts->shape = shape.data;
}

void
typedpg_range_parts(const char *literal, TypedpgParts *parts)
{
	char	   *lower;
	char	   *upper;
	char		flags = typedpg_split_range(literal, &lower, &upper);

	recording = parts;
	record_part(RANGE_HAS_LBOUND(flags) ? lower : NULL);
	record_part(RANGE_HAS_UBOUND(flags) ? upper : NULL);
	parts->shape = psprintf("%d %d %d", (flags & RANGE_EMPTY) != 0,
							(flags & RANGE_LB_INC) != 0,
							(flags & RANGE_UB_INC) != 0);
}

void
typedpg_multirange_parts(const char *literal, TypedpgParts *parts)
{
	FmgrInfo	part;

	start(parts, &part);
	parts_are_ranges = true;
	typedpg_split_multirange(literal, &part);
	parts->shape = "";
}

void
typedpg_record_parts(const char *literal, int ncolumns, TypedpgParts *parts)
{
	FmgrInfo	part;

	start(parts, &part);
	typedpg_split_record(literal, ncolumns, &part);
	parts->shape = "";
}
