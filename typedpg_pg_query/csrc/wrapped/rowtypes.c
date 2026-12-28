/*
 * PostgreSQL's rowtypes.c, and record_in() called with a function of
 * csrc/pg/parts.c in place of the columns' input functions: what it keeps
 * between calls (RecordIOData) is a type of this file.
 */
#include "postgres.h"
#include "access/htup_details.h"
#include "funcapi.h"

/* The row itself is of no use (heaptuple.c isn't carried): an empty one. */
static HeapTuple
form_no_row(TupleDesc desc, const Datum *values, const bool *nulls)
{
	HeapTuple	tuple = palloc0(sizeof(HeapTupleData));

	tuple->t_len = SizeofHeapTupleHeader;
	tuple->t_data = palloc0(SizeofHeapTupleHeader);
	return tuple;
}

#define heap_form_tuple(desc, values, nulls) form_no_row(desc, values, nulls)
#define heap_freetuple(tuple) pfree(tuple)
#define HeapTupleHeaderGetDatum(tuple) PointerGetDatum(tuple)

#include "../../postgres/src/backend/utils/adt/rowtypes.c"

#include "catalog/pg_type_d.h"
#include "utils/fmgroids.h"

#include "parts.h"

int			typedpg_record_columns;

/* Read `literal`, a row of `ncolumns` columns, giving `part` each of them. */
void
typedpg_split_record(const char *literal, int ncolumns, const FmgrInfo *part)
{
	FmgrInfo	flinfo;
	LOCAL_FCINFO(fcinfo, 3);
	Size		size = offsetof(RecordIOData, columns) + ncolumns * sizeof(ColumnIOData);
	RecordIOData *cache = palloc0(size);

	fmgr_info(F_RECORD_IN, &flinfo);
	cache->record_type = RECORDOID;
	cache->record_typmod = 0;
	cache->ncolumns = ncolumns;
	for (int i = 0; i < ncolumns; i++)
	{
		cache->columns[i].column_type = TEXTOID;
		cache->columns[i].proc = *part;
	}
	flinfo.fn_extra = cache;

	InitFunctionCallInfoData(*fcinfo, &flinfo, 3, InvalidOid, NULL, NULL);
	fcinfo->args[0].value = CStringGetDatum(literal);
	fcinfo->args[0].isnull = false;
	fcinfo->args[1].value = ObjectIdGetDatum(RECORDOID);
	fcinfo->args[1].isnull = false;
	fcinfo->args[2].value = Int32GetDatum(0);
	fcinfo->args[2].isnull = false;
	typedpg_record_columns = ncolumns;
	FunctionCallInvoke(fcinfo);
}
