/*
 * parts.h — what an array, range, multirange or record literal is made of.
 *
 * The type of its elements may be the user's, whose values the evaluator
 * can't read: PostgreSQL's own input function splits the literal, handing each
 * element to a function that records it instead of to the element type's input
 * function (csrc/pg/parts.c).
 */
#ifndef TYPEDPG_PARTS_H
#define TYPEDPG_PARTS_H

#include "postgres.h"
#include "fmgr.h"

/* The parts a container literal is read into (csrc/pg/eval.c frees them). */
typedef struct TypedpgParts
{
	/* The lower bound and length of each dimension of an array; the RANGE_*
	 * flags of a range. */
	char	   *shape;
	/* Each part in order: `n;` for a NULL, else `<bytes>:<text>;`. */
	StringInfoData items;
} TypedpgParts;

void		typedpg_array_parts(const char *literal, char delim, TypedpgParts *parts);
void		typedpg_range_parts(const char *literal, TypedpgParts *parts);
void		typedpg_multirange_parts(const char *literal, TypedpgParts *parts);
void		typedpg_record_parts(const char *literal, int ncolumns, TypedpgParts *parts);

/* csrc/wrapped/: the input functions, over the recording function `part`. */
char		typedpg_split_range(const char *literal, char **lower, char **upper);
void		typedpg_split_multirange(const char *literal, const FmgrInfo *part);
void		typedpg_split_record(const char *literal, int ncolumns, const FmgrInfo *part);

/* The row of `ncolumns` text columns typedpg_split_record() reads. */
extern int	typedpg_record_columns;

#endif							/* TYPEDPG_PARTS_H */
