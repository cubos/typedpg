/*
 * eval.c — running one of PostgreSQL's own functions for the analyzer.
 *
 * shim_eval() calls a built-in function (or a type's input or output
 * function) over values given as text and returns the result as text: each
 * value is read by its type's input function and written by its type's
 * output function, so a value always has the type the function declares.
 * The signature comes from the analyzer's allow list.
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
#include "utils/builtins.h"
#include "utils/elog.h"
#include "utils/lsyscache.h"
#include "utils/memutils.h"

#include "shim_internal.h"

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
	EVAL_OUTPUT = 2				/* args[0] written by its output function */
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

typedef struct ShimEvalResult
{
	int			status;
	char		sqlstate[6];
	char	   *text;			/* malloc'd: the value, or the error message */
	char	   *detail;			/* malloc'd, or NULL */
} ShimEvalResult;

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

/* What aset.c allocates its blocks with (csrc/mmgr/aset.c). */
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

static char *
write_value(Oid type, Datum value)
{
	Oid			output;
	bool		varlena;

	getTypeOutputInfo(type, &output, &varlena);
	return OidOutputFunctionCall(output, value);
}

static char *
call_function(Oid func, Oid rettype, int nargs, const ShimEvalArg *args)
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
			value = read_value(args[i].type, args[i].text, -1);
		fcinfo->args[i].value = value;
		fcinfo->args[i].isnull = isnull;
		get_typlenbyval(args[i].type, &len, &byval);
		consts = lappend(consts, makeConst(args[i].type, -1, C_COLLATION_OID,
										   len, value, isnull, byval));
	}
	/* A polymorphic function asks the call for its actual types. */
	flinfo.fn_expr = (Node *) makeFuncExpr(func, rettype, consts, C_COLLATION_OID,
										   C_COLLATION_OID, COERCE_EXPLICIT_CALL);
	result = FunctionCallInvoke(fcinfo);
	return fcinfo->isnull ? NULL : write_value(rettype, result);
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

ShimEvalResult
shim_eval(int op, Oid func, Oid rettype, int32 typmod, int nargs,
		  const ShimEvalArg *args)
{
	ShimEvalResult result = {0};
	MemoryContext ctx;

	shim_enter();
	ctx = AllocSetContextCreate(TopMemoryContext, "typedpg eval",
								ALLOCSET_DEFAULT_SIZES);
	MemoryContextSwitchTo(ctx);
	bytes_used = 0;
	steps_used = 0;
	evaluating = true;
	InterruptPending = true;
	PG_TRY();
	{
		char	   *text;

		session_timezone = pg_tzset("UTC");

		switch ((ShimEvalOp) op)
		{
			case EVAL_INPUT:
				text = write_value(rettype, read_value(rettype, args[0].text, typmod));
				break;
			case EVAL_OUTPUT:
				text = write_value(args[0].type,
								   read_value(args[0].type, args[0].text, -1));
				break;
			default:
				text = call_function(func, rettype, nargs, args);
				break;
		}
		result.status = text ? EVAL_VALUE : EVAL_NULL;
		result.text = text ? strdup(text) : NULL;
	}
	PG_CATCH();
	{
		ErrorData  *edata;

		evaluating = false;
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

/* Whether `prosrc` names a function of fmgr_builtins. */
bool
shim_is_builtin(const char *prosrc)
{
	return OidIsValid(fmgr_internal_function(prosrc));
}
