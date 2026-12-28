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

#include "catalog/pg_authid.h"
#include "catalog/pg_collation.h"
#include "fmgr.h"
#include "regex/regex.h"
#include "miscadmin.h"
#include "nodes/makefuncs.h"
#include "nodes/miscnodes.h"
#include "pgtime.h"
#include "catalog/pg_type_d.h"
#include "utils/builtins.h"
#include "utils/bytea.h"
#include "utils/date.h"
#include "utils/datetime.h"
#include "utils/elog.h"
#include "utils/float.h"
#include "utils/lsyscache.h"
#include "utils/memutils.h"
#include "utils/pg_locale.h"
#include "utils/timestamp.h"

#include "parts.h"
#include "shim_internal.h"
#include "timezone.h"
#include "typedpg_catalog.h"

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
	EVAL_INTERNAL = 3,			/* args[0], a date or time, as its numbers */
	/* args[0]'s text split as a literal of a container type (parts.h) */
	EVAL_ARRAY_PARTS = 4,		/* with the delimiter `func` */
	EVAL_RANGE_PARTS = 5,
	EVAL_MULTIRANGE_PARTS = 6,
	EVAL_RECORD_PARTS = 7,		/* of `func` columns */
	EVAL_REGEX = 8				/* args[0] compiled under the flags `func` */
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
	int			float_digits;	/* extra_float_digits */
	bool		bytea_escape;	/* bytea_output = escape */
} ShimEvalSession;

typedef struct ShimEvalResult
{
	int			status;
	char		sqlstate[6];
	char	   *text;			/* malloc'd: the value, or the error message */
	char	   *detail;			/* malloc'd, or NULL */
	char	   *parts;			/* malloc'd, or NULL: those read, an error or not */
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
 * What differs between servers and moments: the clock and the monetary locale.
 * What reads one is evaluated in several worlds, and is certain when they all
 * give the same: 'today 25:00' is an error any day, a time without a zone
 * takes the session's offset today, and "abc" is no amount of money anywhere.
 */
typedef struct World
{
	TimestampTz now;
	struct lconv locale;
} World;

static const World worlds[] = {
	{
		INT64CONST(34401906123457), /* 2001-02-03 04:05:06.123457 */
		{
			.mon_decimal_point = ".", .mon_thousands_sep = ",", .mon_grouping = "\3",
			.currency_symbol = "$", .positive_sign = "", .negative_sign = "-",
			.frac_digits = 2, .p_cs_precedes = 1, .n_cs_precedes = 1,
			.p_sign_posn = 1, .n_sign_posn = 1
		}
	},
	{
		INT64CONST(721417109654321),	/* 2022-11-10 17:38:29.654321 */
		{
			.mon_decimal_point = ",", .mon_thousands_sep = ".", .mon_grouping = "\3",
			.currency_symbol = "R$", .positive_sign = "", .negative_sign = "-",
			.frac_digits = 2, .p_cs_precedes = 1, .n_cs_precedes = 1,
			.p_sep_by_space = 1, .n_sep_by_space = 1,
			.p_sign_posn = 1, .n_sign_posn = 1
		}
	},
	{
		INT64CONST(1003968000000000),	/* 2031-10-25 00:00:00 */
		{
			.mon_decimal_point = "", .mon_thousands_sep = ",", .mon_grouping = "\3",
			.currency_symbol = "\xef\xbf\xa5", .positive_sign = "", .negative_sign = "-",
			.frac_digits = 0, .p_cs_precedes = 1, .n_cs_precedes = 1,
			.p_sign_posn = 4, .n_sign_posn = 4
		}
	}
};
static const World *world = &worlds[0];
static bool world_read;

/* Whether the clock may be read: by a literal, or by a time of day for its
 * zone.  Nothing else that reads it has one answer. */
static bool clock_allowed;
/* The amount of money cash_in() is reading (csrc/wrapped/cash.c). */
const char *typedpg_money_literal;
/* What the evaluation gives depends on something not known here. */
static bool value_unknown;

TimestampTz
GetCurrentTransactionStartTimestamp(void)
{
	if (!clock_allowed)
		typedpg_unavailable("the clock");
	world_read = true;
	return world->now;
}

/*
 * A currency symbol may be about anything, before or after the amount: only
 * where there is none, or no amount, does a literal read the same everywhere —
 * or where it holds what no locale's symbol, sign or separator is, and none
 * reads.  (Without a digit the text is taken for a mistake: a symbol alone,
 * which only its own locale reads, as zero, is an error.)
 */
struct lconv *
PGLC_localeconv(void)
{
	const char *amount = typedpg_money_literal;

	if (amount && strpbrk(amount, "0123456789") &&
		!strpbrk(amount, "[]{}<>|\\!?#%&*=@^_~`\";:") &&
		amount[strspn(amount, "0123456789+-.,() \t\n\r\v\f")] != '\0')
		typedpg_unavailable("the currency symbol");
	world_read = true;
	return unconstify(struct lconv *, &world->locale);
}

/*
 * The role an aclitem names: some role, if it exists.  An error met before one
 * is looked for is certain; nothing is after.
 */
Oid
typedpg_some_role(void)
{
	if (!evaluating)
		return InvalidOid;
	value_unknown = true;
	return BOOTSTRAP_SUPERUSERID;
}

/* Whether the C collation stands for any other: a literal is read by it. */
bool
typedpg_reading_literal(void)
{
	return evaluating && clock_allowed;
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
	bool		saved = clock_allowed;
	Datum		value;

	clock_allowed = true;
	value = read_value(type, text, -1);
	clock_allowed = saved;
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
 * A value in the text read_canonical() reads.  Functions build values their
 * type's input function doesn't: a date past its limits, a circle of a
 * negative radius, a box whose corners are the wrong way around.  They have no
 * such text.
 */
static char *
write_canonical(Oid type, Datum value)
{
	char	   *text = write_value(type, value);
	ErrorSaveContext escontext = {T_ErrorSaveContext};
	Oid			input;
	Oid			ioparam;
	FmgrInfo	flinfo;
	Datum		again;
	bool		saved_allowed = clock_allowed;
	bool		saved_read = world_read;
	bool		same;

	getTypeInputInfo(type, &input, &ioparam);
	fmgr_info(input, &flinfo);
	/* (time_in looks at the clock, for a zone the text doesn't have.) */
	clock_allowed = true;
	same = InputFunctionCallSafe(&flinfo, text, ioparam, -1, (Node *) &escontext,
								 &again) &&
		strcmp(text, write_value(type, again)) == 0;
	clock_allowed = saved_allowed;
	world_read = saved_read;
	if (!same)
		typedpg_unavailable("the text of the value");
	return text;
}

/* The settings values are read and written under. */
static void
canonical_settings(void)
{
	DateStyle = USE_ISO_DATES;
	DateOrder = DATEORDER_MDY;
	IntervalStyle = INTSTYLE_ISO_8601;
	extra_float_digits = 1;
	bytea_output = BYTEA_OUTPUT_HEX;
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
	extra_float_digits = session->float_digits;
	bytea_output = session->bytea_escape ? BYTEA_OUTPUT_ESCAPE : BYTEA_OUTPUT_HEX;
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

/* The type of the values an array, range or multirange type holds. */
static Oid
element_type(Oid type)
{
	Oid			elem = get_element_type(type);

	if (OidIsValid(elem))
		return element_type(elem);
	for (int i = 0; i < typedpg_builtin_nranges; i++)
		if (typedpg_builtin_ranges[i].rngtypid == type ||
			typedpg_builtin_ranges[i].rngmultitypid == type)
			return typedpg_builtin_ranges[i].rngsubtype;
	return type;
}

static char *
evaluate(ShimEvalOp op, Oid func, Oid rettype, int32 typmod, int nargs,
		 const ShimEvalArg *args, const ShimEvalSession *session, pg_tz *zone,
		 TypedpgParts *parts)
{
	char	   *text;
	Datum		value;
	Oid			elem;

	switch (op)
	{
		case EVAL_INPUT:
			session_settings(session, zone);
			elem = element_type(rettype);
			/* sscanf()'s %2x takes a lone "0x" or not, depending on the libc. */
			if (elem == MACADDROID &&
				(strstr(args[0].text, "0x") || strstr(args[0].text, "0X")))
				typedpg_unavailable("the libc's sscanf");
			typedpg_offsets_discarded = elem == DATEOID ||
				elem == TIMEOID || elem == TIMESTAMPOID;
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
		case EVAL_ARRAY_PARTS:
			typedpg_array_parts(args[0].text, (char) func, parts);
			return parts->shape;
		case EVAL_RANGE_PARTS:
			typedpg_range_parts(args[0].text, parts);
			return parts->shape;
		case EVAL_MULTIRANGE_PARTS:
			typedpg_multirange_parts(args[0].text, parts);
			return parts->shape;
		case EVAL_RECORD_PARTS:
			typedpg_record_parts(args[0].text, (int) func, parts);
			return parts->shape;
		case EVAL_REGEX:
			RE_compile_and_cache(cstring_to_text(args[0].text), (int) func,
								 C_COLLATION_OID);
			return "";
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

/* The result in the current world. */
static ShimEvalResult
evaluate_once(ShimEvalOp op, Oid func, Oid rettype,
			int32 typmod, int nargs, const ShimEvalArg *args,
			const ShimEvalSession *session)
{
	ShimEvalResult result = {0};
	MemoryContext ctx;
	TypedpgParts parts = {0};

	shim_enter();
	ctx = AllocSetContextCreate(TopMemoryContext, "typedpg eval",
								ALLOCSET_DEFAULT_SIZES);
	MemoryContextSwitchTo(ctx);
	initStringInfo(&parts.items);
	bytes_used = 0;
	steps_used = 0;
	clock_allowed = op == EVAL_INPUT || rettype == TIMETZOID;
	typedpg_money_literal = NULL;
	value_unknown = false;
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
		text = evaluate(op, func, rettype, typmod, nargs, args, session, zone,
						&parts);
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
		if (value_unknown || uncertain(edata->sqlerrcode))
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
	clock_allowed = false;
	if (result.status == EVAL_VALUE && value_unknown)
		result.status = EVAL_UNKNOWN;
	if (parts.items.len > 0)
		result.parts = strdup(parts.items.data);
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
	free(result.parts);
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
	ShimEvalResult result;

	world = &worlds[0];
	world_read = false;
	result = evaluate_once(op, func, rettype, typmod, nargs, args, session);
	for (int i = 1; world_read && i < lengthof(worlds); i++)
	{
		ShimEvalResult again;
		bool		same;

		world = &worlds[i];
		again = evaluate_once(op, func, rettype, typmod, nargs, args, session);
		same = result.status == again.status && same_text(result.text, again.text);
		shim_eval_free(again);
		if (!same)
		{
			shim_eval_free(result);
			return (ShimEvalResult) {.status = EVAL_UNKNOWN};
		}
	}
	return result;
}

/* The comparison function of a built-in type's default btree operator class. */
Oid
shim_comparison(Oid type)
{
	for (int i = 0; i < typedpg_builtin_norders; i++)
		if (typedpg_builtin_orders[i].type == type)
			return typedpg_builtin_orders[i].cmp;
	return InvalidOid;
}

/* Whether `prosrc` names a function of fmgr_builtins. */
bool
shim_is_builtin(const char *prosrc)
{
	return OidIsValid(fmgr_internal_function(prosrc));
}
