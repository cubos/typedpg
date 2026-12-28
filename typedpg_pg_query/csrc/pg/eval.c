/*
 * eval.c — running one of PostgreSQL's own functions for the analyzer.
 *
 * shim_eval() calls a built-in function (or a type's input or output
 * function) over values given as text and returns the result as text: each
 * value is read by its type's input function and written by its type's
 * output function, so a value always has the type the function declares.
 * The signature comes from the analyzer's allow list.
 *
 * The text of a value is the one that reads the same whatever the session's
 * settings: DateStyle ISO, TimeZone UTC, IntervalStyle iso_8601.  Only the
 * function itself, the text an input function is given and the one an output
 * function gives are under the session's.
 *
 * It runs inside the user's rustc, so nothing it does may end the process,
 * wait, or depend on the machine:
 *
 * - memory and steps are budgeted, by counts that are the same on every
 *   run: past either, the evaluation is unknown;
 * - reaching a part of the server the crate does not carry
 *   (typedpg_unavailable) is unknown, never an error of the user's;
 * - so is an internal error (XX000), or one about this process's own limits
 *   (stack depth, memory).
 *
 * Every other ERROR is the one a server raises: its SQLSTATE, message and
 * detail are returned.
 */
#include "postgres.h"

#include "catalog/pg_collation.h"
#include "fmgr.h"
#include "miscadmin.h"
#include "nodes/makefuncs.h"
#include "pgtime.h"
#include "catalog/pg_type_d.h"
#include "utils/builtins.h"
#include "utils/date.h"
#include "utils/datetime.h"
#include "utils/elog.h"
#include "utils/lsyscache.h"
#include "utils/memutils.h"
#include "utils/timestamp.h"

#include "shim_internal.h"
#include "timezone.h"

#include <stdlib.h>
#include <string.h>

/* Bytes of large blocks one evaluation may ask for, in all. */
#define EVAL_MAX_BYTES ((size_t) 64 * 1024 * 1024)
/*
 * Blocks up to this size are not charged: a context's first block may come
 * from aset.c's free list instead of malloc(), depending on what ran before,
 * and the count must not.
 */
#define EVAL_FREE_BLOCK ((size_t) 16 * 1024)
/* CHECK_FOR_INTERRUPTS() one evaluation may run. */
#define EVAL_MAX_STEPS 200000

typedef enum ShimEvalOp
{
	EVAL_CALL = 0,				/* function `func` over the arguments */
	EVAL_INPUT = 1,				/* args[0]'s text read as `rettype` */
	EVAL_OUTPUT = 2,			/* args[0] written by its output function */
	EVAL_INTERNAL = 3			/* args[0], a date or time, as its numbers */
} ShimEvalOp;

typedef enum ShimEvalStatus
{
	EVAL_VALUE = 0,
	EVAL_NULL = 1,
	EVAL_ERROR = 2,
	EVAL_UNKNOWN = 3
} ShimEvalStatus;

typedef struct ShimEvalArg
{
	Oid			type;
	const char *text;			/* NULL: SQL NULL */
} ShimEvalArg;

typedef struct ShimEvalSession
{
	int			date_style;		/* USE_ISO_DATES... */
	int			date_order;		/* DATEORDER_YMD... */
	int			interval_style; /* INTSTYLE_POSTGRES... */
	const char *timezone;		/* NULL: not known */
} ShimEvalSession;

typedef struct ShimEvalResult
{
	int			status;
	char		sqlstate[6];
	char	   *text;			/* malloc'd: the value, or the error message */
	char	   *detail;			/* malloc'd, or NULL */
} ShimEvalResult;

extern void typedpg_unavailable(const char *name);

static bool evaluating = false;
static size_t bytes_used;
static int	steps_used;

static void
charge_memory(size_t size)
{
	if (!evaluating || size <= EVAL_FREE_BLOCK)
		return;
	bytes_used += size;
	if (size > EVAL_MAX_BYTES || bytes_used > EVAL_MAX_BYTES)
		ereport(ERROR,
				(errcode(ERRCODE_TYPEDPG_UNAVAILABLE),
				 errmsg_internal("typedpg: evaluation memory budget exceeded")));
}

/* What aset.c allocates its blocks with (csrc/wrapped/aset.c). */
void *
typedpg_malloc(size_t size)
{
	charge_memory(size);
	return malloc(size);
}

void *
typedpg_realloc(void *ptr, size_t size)
{
	charge_memory(size);
	return realloc(ptr, size);
}

/*
 * The clock: "unavailable", but where a literal is read or a time of day is
 * given its zone, which use it without depending on it: 'today 25:00' is an
 * error any day, and a time without a zone takes the session's offset today,
 * the same any day when the session's zone has one.  What reads it is
 * evaluated at two instants (shim_eval()).
 */
static const TimestampTz instants[] = {
	INT64CONST(34401906123457),		/* 2001-02-03 04:05:06.123457 */
	INT64CONST(721417109654321)		/* 2022-11-10 17:38:29.654321 */
};
static const TimestampTz *clock_instant = NULL;
static bool clock_read;

TimestampTz
GetCurrentTransactionStartTimestamp(void)
{
	if (clock_instant == NULL)
		typedpg_unavailable("the clock");
	clock_read = true;
	return *clock_instant;
}

/* CHECK_FOR_INTERRUPTS(), with InterruptPending set for the evaluation. */
void
ProcessInterrupts(void)
{
	if (!evaluating)
		return;
	if (++steps_used > EVAL_MAX_STEPS)
		ereport(ERROR,
				(errcode(ERRCODE_TYPEDPG_UNAVAILABLE),
				 errmsg_internal("typedpg: evaluation step budget exceeded")));
}

/* No function is ever called as an aggregate's. */
int
AggCheckCallContext(FunctionCallInfo fcinfo, MemoryContext *aggcontext)
{
	if (aggcontext)
		*aggcontext = NULL;
	return 0;
}

static Datum
read_value(Oid type, const char *text, int32 typmod)
{
	Oid			input;
	Oid			ioparam;

	getTypeInputInfo(type, &input, &ioparam);
	return OidInputFunctionCall(input, unconstify(char *, text), ioparam, typmod);
}

/* A value in the text that reads the same under any setting. */
static Datum
read_canonical(Oid type, const char *text)
{
	const TimestampTz *saved = clock_instant;
	Datum		value;

	if (clock_instant == NULL)
		clock_instant = &instants[0];
	value = read_value(type, text, -1);
	clock_instant = saved;
	return value;
}

static char *
write_value(Oid type, Datum value)
{
	Oid			output;
	bool		varlena;

	getTypeOutputInfo(type, &output, &varlena);
	return OidOutputFunctionCall(output, value);
}

/*
 * A value in the text read_canonical() reads.  Rounding or a time zone may
 * take a date past the limits its input function has: it has no such text.
 */
static char *
write_canonical(Oid type, Datum value)
{
	bool		valid = true;

	if (type == DATEOID)
		valid = DATE_NOT_FINITE(DatumGetDateADT(value)) ||
			IS_VALID_DATE(DatumGetDateADT(value));
	else if (type == TIMESTAMPOID || type == TIMESTAMPTZOID)
		valid = TIMESTAMP_NOT_FINITE(DatumGetTimestamp(value)) ||
			IS_VALID_TIMESTAMP(DatumGetTimestamp(value));
	if (!valid)
		typedpg_unavailable("the text of a date out of range");
	return write_value(type, value);
}

/* The settings values are read and written under. */
static void
canonical_settings(void)
{
	DateStyle = USE_ISO_DATES;
	DateOrder = DATEORDER_MDY;
	IntervalStyle = INTSTYLE_ISO_8601;
	session_timezone = pg_tzset("UTC");
	ClearTimeZoneAbbrevCache();
}

/* `zone` is `session`'s, already looked up. */
static void
session_settings(const ShimEvalSession *session, pg_tz *zone)
{
	DateStyle = session->date_style;
	DateOrder = session->date_order;
	IntervalStyle = session->interval_style;
	session_timezone = zone;
	ClearTimeZoneAbbrevCache();
}

/*
 * The numbers a value holds: days or microseconds since 2000-01-01 (midnight
 * for a time), or an interval's months, days and microseconds; infinities are
 * the extremes.
 */
static char *
internal_value(Oid type, Datum value)
{
	switch (type)
	{
		case DATEOID:
			return psprintf("%d", DatumGetDateADT(value));
		case TIMEOID:
		case TIMESTAMPOID:
		case TIMESTAMPTZOID:
			return psprintf(INT64_FORMAT, DatumGetInt64(value));
		case INTERVALOID:
			{
				Interval   *i = DatumGetIntervalP(value);

				return psprintf("%d %d " INT64_FORMAT, i->month, i->day, i->time);
			}
		default:
			typedpg_unavailable("the numbers of a value of another type");
	}
	return NULL;
}

static char *
call_function(Oid func, Oid rettype, int nargs, const ShimEvalArg *args,
			  const ShimEvalSession *session, pg_tz *zone)
{
	FmgrInfo	flinfo;
	LOCAL_FCINFO(fcinfo, FUNC_MAX_ARGS);
	List	   *consts = NIL;
	Datum		result;

	fmgr_info(func, &flinfo);
	InitFunctionCallInfoData(*fcinfo, &flinfo, nargs, C_COLLATION_OID, NULL, NULL);
	for (int i = 0; i < nargs; i++)
	{
		bool		isnull = args[i].text == NULL;
		Datum		value = (Datum) 0;
		int16		len;
		bool		byval;

		/*
		 * The C function is strict whatever a migration made of its pg_proc
		 * row (ALTER FUNCTION ... CALLED ON NULL INPUT): it reads its
		 * arguments without looking at their isnull flags.
		 */
		if (isnull && flinfo.fn_strict)
			ereport(ERROR,
					(errcode(ERRCODE_TYPEDPG_UNAVAILABLE),
					 errmsg_internal("typedpg: NULL given to a strict function")));
		if (!isnull)
			value = read_canonical(args[i].type, args[i].text);
		fcinfo->args[i].value = value;
		fcinfo->args[i].isnull = isnull;
		get_typlenbyval(args[i].type, &len, &byval);
		consts = lappend(consts, makeConst(args[i].type, -1, C_COLLATION_OID,
										   len, value, isnull, byval));
	}
	/* A polymorphic function asks the call for its actual types. */
	flinfo.fn_expr = (Node *) makeFuncExpr(func, rettype, consts, C_COLLATION_OID,
										   C_COLLATION_OID, COERCE_EXPLICIT_CALL);
	session_settings(session, zone);
	result = FunctionCallInvoke(fcinfo);
	canonical_settings();
	return fcinfo->isnull ? NULL : write_canonical(rettype, result);
}

static char *
evaluate(ShimEvalOp op, Oid func, Oid rettype, int32 typmod, int nargs,
		 const ShimEvalArg *args, const ShimEvalSession *session, pg_tz *zone)
{
	char	   *text;
	Datum		value;

	switch (op)
	{
		case EVAL_INPUT:
			session_settings(session, zone);
			typedpg_offsets_discarded = rettype == DATEOID ||
				rettype == TIMEOID || rettype == TIMESTAMPOID;
			value = read_value(rettype, args[0].text, typmod);
			typedpg_offsets_discarded = false;
			canonical_settings();
			return write_canonical(rettype, value);
		case EVAL_OUTPUT:
			value = read_canonical(args[0].type, args[0].text);
			session_settings(session, zone);
			text = write_value(args[0].type, value);
			canonical_settings();
			return text;
		case EVAL_INTERNAL:
			return internal_value(args[0].type,
								  read_canonical(args[0].type, args[0].text));
		default:
			return call_function(func, rettype, nargs, args, session, zone);
	}
}

/* Whether the caught error says nothing certain of what a server does. */
static bool
uncertain(int sqlerrcode)
{
	return sqlerrcode == ERRCODE_TYPEDPG_UNAVAILABLE ||
		sqlerrcode == ERRCODE_INTERNAL_ERROR ||
		sqlerrcode == ERRCODE_OUT_OF_MEMORY ||
		sqlerrcode == ERRCODE_STATEMENT_TOO_COMPLEX;
}

/* The result at `instant` (NULL: the clock is unavailable). */
static ShimEvalResult
evaluate_at(const TimestampTz *instant, ShimEvalOp op, Oid func, Oid rettype,
			int32 typmod, int nargs, const ShimEvalArg *args,
			const ShimEvalSession *session)
{
	ShimEvalResult result = {0};
	MemoryContext ctx;

	shim_enter();
	ctx = AllocSetContextCreate(TopMemoryContext, "typedpg eval",
								ALLOCSET_DEFAULT_SIZES);
	MemoryContextSwitchTo(ctx);
	bytes_used = 0;
	steps_used = 0;
	clock_instant = instant;
	evaluating = true;
	InterruptPending = true;
	PG_TRY();
	{
		char	   *text;
		pg_tz	   *zone;

		typedpg_init_abbrevs();
		canonical_settings();
		zone = session->timezone ? typedpg_session_zone(session->timezone) :
			typedpg_unknown_zone();
		text = evaluate(op, func, rettype, typmod, nargs, args, session, zone);
		result.status = text ? EVAL_VALUE : EVAL_NULL;
		result.text = text ? strdup(text) : NULL;
	}
	PG_CATCH();
	{
		ErrorData  *edata;

		evaluating = false;
		typedpg_offsets_discarded = false;
		MemoryContextSwitchTo(ctx);
		edata = CopyErrorData();
		FlushErrorState();
		if (uncertain(edata->sqlerrcode))
			result.status = EVAL_UNKNOWN;
		else
		{
			result.status = EVAL_ERROR;
			strlcpy(result.sqlstate, unpack_sql_state(edata->sqlerrcode),
					sizeof(result.sqlstate));
			result.detail = edata->detail ? strdup(edata->detail) : NULL;
		}
		result.text = edata->message ? strdup(edata->message) : NULL;
	}
	PG_END_TRY();
	InterruptPending = false;
	evaluating = false;
	clock_instant = NULL;
	MemoryContextSwitchTo(TopMemoryContext);
	MemoryContextDelete(ctx);
	shim_leave();
	return result;
}

void
shim_eval_free(ShimEvalResult result)
{
	free(result.text);
	free(result.detail);
}

static bool
same_text(const char *a, const char *b)
{
	return a == b || (a && b && strcmp(a, b) == 0);
}

ShimEvalResult
shim_eval(int op, Oid func, Oid rettype, int32 typmod, int nargs,
		  const ShimEvalArg *args, const ShimEvalSession *session)
{
	bool		has_clock = op == EVAL_INPUT || rettype == TIMETZOID;
	ShimEvalResult result;
	ShimEvalResult again;

	clock_read = false;
	result = evaluate_at(has_clock ? &instants[0] : NULL, op, func, rettype,
						 typmod, nargs, args, session);
	if (!has_clock || !clock_read)
		return result;
	again = evaluate_at(&instants[1], op, func, rettype, typmod, nargs, args,
						session);
	if (result.status != again.status || !same_text(result.text, again.text))
	{
		shim_eval_free(result);
		result = (ShimEvalResult) {.status = EVAL_UNKNOWN,
								   .text = strdup("typedpg: the clock is not available")};
	}
	shim_eval_free(again);
	return result;
}

/* Whether `prosrc` names a function of fmgr_builtins. */
bool
shim_is_builtin(const char *prosrc)
{
	return OidIsValid(fmgr_internal_function(prosrc));
}
