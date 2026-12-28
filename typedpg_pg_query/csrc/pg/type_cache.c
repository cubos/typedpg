/*
 * type_cache.c — lookup_type_cache(), as far as compiling PL/pgSQL and running
 * functions over constants need it.
 *
 * PostgreSQL's typcache.c takes its composite types' descriptors from the
 * relation cache, which typedpg does not carry (a Relation needs the storage
 * manager and the shared buffers).  PL/pgSQL's build_datatype asks the type
 * cache for exactly two things while compiling: a composite type's descriptor
 * (it only requires it to exist — the descriptor is kept to detect changes at
 * execution time), and a domain's base type.  Both are built here from the
 * syscache instead, which is backed by the caller's catalog.
 *
 * The catalog exposes a relation's attributes by number but not by
 * enumeration and without names, so the descriptor holds the columns
 * 1..n the catalog answers for and names them "att<n>".  Nothing typedpg does
 * with the descriptor reads those names; %TYPE reaches a column by name
 * through the ATTNAME syscache entry, which keeps the real one.
 *
 * An array's or a range's functions ask it how the values of the built-in
 * types compare, and what a built-in range type is made of: that comes from
 * the release's bootstrap catalog (postgres/typedpg/builtin_catalog.c).
 */
#include "postgres.h"
#include "access/htup_details.h"
#include "access/tupdesc.h"
#include "catalog/pg_type.h"
#include "utils/fmgroids.h"
#include "utils/lsyscache.h"
#include "utils/syscache.h"
#include "utils/typcache.h"

#include "parts.h"
#include "typedpg_catalog.h"

extern void typedpg_unavailable(const char *name);

static uint64 next_tupdesc_id = 1;

static TupleDesc
build_composite_tupdesc(Oid relid)
{
	const TypedpgCatalog *catalog = typedpg_catalog();
	TupleDesc	desc;
	TypedpgAttribute attr;
	int			natts = 0;

	if (catalog != NULL && OidIsValid(relid))
	{
		while (natts < MaxHeapAttributeNumber &&
			   catalog->attribute_by_number(catalog->ctx, relid, natts + 1, &attr))
			natts++;
	}

	desc = CreateTemplateTupleDesc(natts);
	for (int i = 1; i <= natts; i++)
	{
		if (!catalog->attribute_by_number(catalog->ctx, relid, i, &attr))
			continue;
		TupleDescInitEntry(desc, (AttrNumber) i, psprintf("att%d", i),
						   attr.atttypid, attr.atttypmod, 0);
		if (OidIsValid(attr.attcollation))
			TupleDescInitEntryCollation(desc, (AttrNumber) i, attr.attcollation);
	}
	return desc;
}

/* A row type: only the one typedpg_split_record() reads a literal as. */
TupleDesc
lookup_rowtype_tupdesc(Oid type_id, int32 typmod)
{
	TupleDesc	desc;

	if (type_id != RECORDOID || typmod < 0)
		typedpg_unavailable("the columns of a row type");
	desc = CreateTemplateTupleDesc(typedpg_record_columns);
	for (int i = 1; i <= typedpg_record_columns; i++)
		TupleDescInitEntry(desc, (AttrNumber) i, NULL, TEXTOID, -1, 0);
	return desc;
}

/* The type whose default btree operator class `type` uses
 * (GetDefaultOpClass()): a binary-coercible one when it has none. */
static Oid
ordered_as(Oid type_id, char typtype, Oid typsubscript)
{
	switch (type_id)
	{
		case VARCHAROID:
			return TEXTOID;
		case CIDROID:
			return INETOID;
	}
	if (typtype == TYPTYPE_RANGE)
		return ANYRANGEOID;
	if (typtype == TYPTYPE_MULTIRANGE)
		return ANYMULTIRANGEOID;
	if (typsubscript == F_ARRAY_SUBSCRIPT_HANDLER)
		return ANYARRAYOID;
	return type_id;
}

static void
set_order(TypeCacheEntry *entry)
{
	Oid			as = ordered_as(entry->type_id, entry->typtype, entry->typsubscript);

	for (int i = 0; i < typedpg_builtin_norders; i++)
	{
		const TypedpgOrder *order = &typedpg_builtin_orders[i];

		if (order->type != as)
			continue;
		entry->cmp_proc = order->cmp;
		fmgr_info(order->cmp, &entry->cmp_proc_finfo);
		fmgr_info(order->eq, &entry->eq_opr_finfo);
	}
}

static void
set_range(TypeCacheEntry *entry)
{
	for (int i = 0; i < typedpg_builtin_nranges; i++)
	{
		const TypedpgRange *range = &typedpg_builtin_ranges[i];

		if (range->rngmultitypid == entry->type_id)
			entry->rngtype = lookup_type_cache(range->rngtypid, TYPECACHE_RANGE_INFO);
		if (range->rngtypid != entry->type_id)
			continue;
		entry->rngelemtype = lookup_type_cache(range->rngsubtype, TYPECACHE_CMP_PROC_FINFO);
		entry->rng_collation = InvalidOid;
		entry->rng_cmp_proc_finfo = entry->rngelemtype->cmp_proc_finfo;
		if (OidIsValid(range->rngcanonical))
			fmgr_info(range->rngcanonical, &entry->rng_canonical_finfo);
		fmgr_info(range->rngsubdiff, &entry->rng_subdiff_finfo);
	}
}

TypeCacheEntry *
lookup_type_cache(Oid type_id, int flags)
{
	TypeCacheEntry *entry = palloc0(sizeof(TypeCacheEntry));
	HeapTuple	tup = SearchSysCache1(TYPEOID, ObjectIdGetDatum(type_id));
	Form_pg_type t;

	if (!HeapTupleIsValid(tup))
		elog(ERROR, "cache lookup failed for type %u", type_id);
	t = (Form_pg_type) GETSTRUCT(tup);

	entry->type_id = type_id;
	entry->typlen = t->typlen;
	entry->typbyval = t->typbyval;
	entry->typalign = t->typalign;
	entry->typstorage = t->typstorage;
	entry->typtype = t->typtype;
	entry->typrelid = t->typrelid;
	entry->typsubscript = t->typsubscript;
	entry->typelem = t->typelem;
	entry->typarray = t->typarray;
	entry->typcollation = t->typcollation;
	entry->domainBaseType = t->typbasetype;
	entry->domainBaseTypmod = t->typtypmod;

	if ((flags & TYPECACHE_TUPDESC) != 0 && t->typtype == TYPTYPE_COMPOSITE)
	{
		entry->tupDesc = build_composite_tupdesc(t->typrelid);
		entry->tupDesc_identifier = next_tupdesc_id++;
	}

	if ((flags & (TYPECACHE_CMP_PROC | TYPECACHE_CMP_PROC_FINFO |
				  TYPECACHE_EQ_OPR | TYPECACHE_EQ_OPR_FINFO)) != 0)
		set_order(entry);
	if (t->typtype == TYPTYPE_RANGE || t->typtype == TYPTYPE_MULTIRANGE)
		set_range(entry);

	ReleaseSysCache(tup);
	return entry;
}
