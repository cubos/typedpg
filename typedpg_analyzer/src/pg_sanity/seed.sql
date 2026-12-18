-- Adversarial data seeding for the nullability soundness oracle
-- (`pg_sanity/soundness.rs`). Created once per query session as temporary
-- functions: they live in that session's `pg_temp` schema only, so the
-- migrations session (and every catalog comparison it drives) never sees
-- them. Everything they insert runs inside a transaction the oracle rolls
-- back.
--
-- `typedpg_sample(typ, variant)` returns an SQL expression of type `typ`
-- (or NULL when no candidate value is accepted by the type's input
-- function and domain constraints). Variant 1 is the adversarial value —
-- a composite with every field NULL, an array holding a NULL element, an
-- empty range, an infinite date, timestamp or interval — and variant 2 a
-- "full" one with every part non-NULL.
--
-- `typedpg_seed(mode)` inserts one row into every user table it can:
-- mode 1 leaves every nullable column NULL, mode 2 fills every column.
-- Mode 3 adds rows mixing the two to the tables with CHECK constraints —
-- one nullable column NULL and the rest filled, or the other way round,
-- under both variants — so constraints tying columns together
-- (`kind <> 'a' OR a_id IS NOT NULL`) get rows on each of their sides.
-- Modes 4 and 5 add rows holding boundary values, one column at a time
-- (see `typedpg_seed_values`): mode 4 the literals of CHECK constraints
-- and their neighbours, enum labels and the query's literals `lits`,
-- mode 5 each type's special values (NaN, infinities, integer extremes,
-- the empty string).
-- Foreign keys take the referenced table's first key, so tables are
-- retried in passes until no pass makes progress (a parent seeded in pass
-- 1 unblocks its children in pass 2). Every mode inserts into the
-- relations `typedpg_targets` lists: a table, or each partition of a RANGE
-- or LIST partitioned one with its key set to values its bound takes. It
-- returns the INSERTs that succeeded (`insert`), the relations it could
-- not seed (`skip`, with the error of their first attempt, or a foreign
-- table's "not seedable"), and after each skip the OIDs of the relations
-- it leaves empty (`unseeded`: the skipped one and its partitions).

CREATE FUNCTION pg_temp.typedpg_candidates(typ oid, variant int, depth int)
RETURNS text[]
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    t pg_type;
    out text[] := '{}';
    pairs text[][];
    i int;
    n int;
    elem text;
    fields text[];
    a record;
    f text;
BEGIN
    SELECT * INTO t FROM pg_type WHERE oid = typ;
    IF NOT FOUND OR depth > 3 THEN
        RETURN out;
    END IF;
    IF t.typtype = 'd' THEN
        -- The base type's candidates; the caller's cast to the domain
        -- applies the domain's constraints.
        RETURN pg_temp.typedpg_candidates(t.typbasetype, variant, depth);
    ELSIF t.typtype = 'e' THEN
        SELECT array_agg(quote_literal(l) ORDER BY o) INTO out
        FROM (
            SELECT enumlabel AS l, enumsortorder AS o FROM pg_enum
            WHERE enumtypid = typ ORDER BY enumsortorder
            OFFSET variant - 1 LIMIT 1
        ) s;
        IF out IS NULL THEN
            SELECT array_agg(quote_literal(enumlabel)) INTO out
            FROM (SELECT enumlabel FROM pg_enum WHERE enumtypid = typ
                  ORDER BY enumsortorder LIMIT 1) s;
        END IF;
        RETURN coalesce(out, '{}');
    ELSIF t.typtype = 'c' THEN
        SELECT count(*) INTO n FROM pg_attribute
        WHERE attrelid = t.typrelid AND attnum > 0 AND NOT attisdropped;
        IF variant = 1 THEN
            -- Every field NULL: '(,,)' has one empty (NULL) field per slot.
            RETURN ARRAY[quote_literal('(' || repeat(',', greatest(n - 1, 0)) || ')')];
        END IF;
        fields := '{}';
        FOR a IN SELECT atttypid FROM pg_attribute
                 WHERE attrelid = t.typrelid AND attnum > 0 AND NOT attisdropped
                 ORDER BY attnum
        LOOP
            f := pg_temp.typedpg_sample(a.atttypid, variant, depth + 1);
            fields := fields || coalesce(f, 'NULL');
        END LOOP;
        IF n = 0 THEN
            RETURN ARRAY['''()'''];
        END IF;
        RETURN ARRAY['ROW(' || array_to_string(fields, ', ') || ')'];
    ELSIF t.typtype = 'r' THEN
        RETURN CASE WHEN variant = 1 THEN ARRAY['''empty'''] ELSE ARRAY['''(,)'''] END;
    ELSIF t.typtype = 'm' THEN
        RETURN CASE WHEN variant = 1 THEN ARRAY['''{}'''] ELSE ARRAY['''{"(,)"}'''] END;
    ELSIF t.typcategory = 'A' AND t.typelem <> 0 THEN
        elem := pg_temp.typedpg_sample(t.typelem, variant, depth + 1);
        IF variant = 1 THEN
            out := ARRAY['''{NULL}'''];
        END IF;
        IF elem IS NOT NULL THEN
            out := out || ('ARRAY[' || elem || ']');
        END IF;
        RETURN out || '''{}'''::text;
    END IF;

    -- Base types: per-category literals first, then a generic pool.
    -- Each pair is (variant 1, variant 2).
    pairs := CASE t.typcategory
        WHEN 'B' THEN ARRAY[['false', 'true']]
        WHEN 'S' THEN ARRAY[['a', 'b']]
        WHEN 'N' THEN ARRAY[['1', '2']]
        WHEN 'D' THEN ARRAY[['infinity', '2001-01-01'], ['2000-01-01', '2001-01-01'],
                            ['01:00', '02:00']]
        WHEN 'T' THEN ARRAY[['infinity', '2 days'], ['1 day', '2 days']]
        WHEN 'I' THEN ARRAY[['127.0.0.1', '127.0.0.2']]
        WHEN 'G' THEN ARRAY[['(0,0)', '(1,1)'], ['((0,0),(1,1))', '((0,0),(2,2))'],
                            ['{1,1,1}', '{1,2,1}'], ['<(0,0),1>', '<(0,0),2>']]
        WHEN 'V' THEN ARRAY[['1', '0']]
        -- jsonb (and other 'U' types, which reject it): an object with
        -- the keys a JSON constraint may require; adversarially, an array
        -- holding them as strings (`? 'a'` is TRUE of it too).
        WHEN 'U' THEN ARRAY[['["a", "k", "n"]', '{"a": "a", "k": 1, "n": {"x": 1}}']]
        ELSE ARRAY[['1', '2']]
    END || ARRAY[
        ['1', '2'], ['a', 'b'], ['false', 'true'],
        ['00000000-0000-0000-0000-000000000001', '00000000-0000-0000-0000-000000000002'],
        ['08:00:2b:01:02:03', '08:00:2b:01:02:04'], ['0/1', '0/2'],
        ['(0,1)', '(0,2)'], ['1:1:', '1:2:'],
        ['{}', '{}'], ['()', '()']
    ];
    FOR i IN 1 .. array_length(pairs, 1) LOOP
        out := out || quote_literal(pairs[i][variant]);
    END LOOP;
    RETURN out;
END
$fn$;

CREATE FUNCTION pg_temp.typedpg_sample(typ oid, variant int, depth int DEFAULT 0)
RETURNS text
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    tname text := format_type(typ, NULL);
    c text;
BEGIN
    FOREACH c IN ARRAY pg_temp.typedpg_candidates(typ, variant, depth) LOOP
        BEGIN
            EXECUTE format('SELECT (%s)::%s', c, tname);
            RETURN format('(%s)::%s', c, tname);
        EXCEPTION WHEN others THEN
            NULL;
        END;
    END LOOP;
    RETURN NULL;
END
$fn$;

-- The text form of a variant-1 sample of `typ`, for binding a non-null
-- parameter in text format.
CREATE FUNCTION pg_temp.typedpg_param_text(typ oid, variant int DEFAULT 1)
RETURNS text
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    e text := pg_temp.typedpg_sample(typ, variant);
    v text;
BEGIN
    IF e IS NULL THEN
        RETURN NULL;
    END IF;
    EXECUTE format('SELECT (%s)::text', e) INTO v;
    RETURN v;
END
$fn$;

-- Whether a value of `typ` can never be NULL (a NOT NULL domain, possibly
-- nested).
CREATE FUNCTION pg_temp.typedpg_type_not_null(typ oid)
RETURNS bool
LANGUAGE sql STABLE SET search_path = pg_catalog, pg_temp AS $fn$
    WITH RECURSIVE d(oid, not_null, base) AS (
        SELECT oid, typnotnull, typbasetype FROM pg_type WHERE oid = typ
        UNION ALL
        SELECT t.oid, t.typnotnull, t.typbasetype
        FROM pg_type t JOIN d ON t.oid = d.base
    )
    SELECT coalesce(bool_or(not_null), false) FROM d
$fn$;

-- The literals of a partition bound's value list (`pg_get_expr` of
-- `relpartbound`, between its parentheses), as printed: quoted strings
-- quoted, numbers, booleans, NULL, MINVALUE and MAXVALUE bare.
CREATE FUNCTION pg_temp.typedpg_bound_literals(list text)
RETURNS text[]
LANGUAGE sql IMMUTABLE SET search_path = pg_catalog, pg_temp AS $fn$
    SELECT coalesce(array_agg(m[1] ORDER BY o), '{}')
    FROM regexp_matches(coalesce(list, ''), '((?:E?''(?:[^'']|'''')*'')|[^[:space:],()]+)', 'g')
         WITH ORDINALITY AS r(m, o)
$fn$;

-- Expressions of type `typ` (typmod `typmod`) for the bound literal `lit`
-- (as `typedpg_bound_literals` returns it) and, with `near`, its
-- neighbours (`typedpg_near`). Nothing for NULL, MINVALUE and MAXVALUE.
CREATE FUNCTION pg_temp.typedpg_bound_exprs(lit text, typ oid, typmod int, near bool)
RETURNS text[]
LANGUAGE plpgsql STABLE SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    tname text := format_type(typ, typmod);
    base oid;
    raw text;
    e text;
    out text[] := '{}';
BEGIN
    IF lit IS NULL OR upper(lit) IN ('NULL', 'MINVALUE', 'MAXVALUE') THEN
        RETURN out;
    END IF;
    IF NOT near THEN
        RETURN ARRAY[format('(%s)::%s', lit, tname)];
    END IF;
    BEGIN
        EXECUTE format('SELECT (%s)::text', lit) INTO raw;
    EXCEPTION WHEN others THEN
        RETURN ARRAY[format('(%s)::%s', lit, tname)];
    END;
    WITH RECURSIVE d(oid, b) AS (
        SELECT oid, typbasetype FROM pg_type WHERE oid = typ
        UNION ALL
        SELECT t.oid, t.typbasetype FROM pg_type t JOIN d ON t.oid = d.b
    )
    SELECT oid INTO base FROM d WHERE b = 0;
    FOREACH e IN ARRAY pg_temp.typedpg_near(raw, coalesce(base, typ)) LOOP
        out := out || format('(%s)::%s', e, tname);
    END LOOP;
    RETURN out;
END
$fn$;

-- The key values partition `child` of `parent` (partitioned by
-- `strategy`, 'l' or 'r', on the columns `keys`) accepts, as a JSON array
-- of variants, each an object mapping a key column's name to candidate
-- expressions (any one of them, the first that fits preferred): a RANGE
-- partition's lower bound (for a MINVALUE, values below the upper bound);
-- a LIST partition's values, and NULL when it lists NULL; a DEFAULT
-- partition's NULL key, and a key outside every other partition (the
-- neighbours of the others' bounds, the type's special and sample
-- values: `typedpg_resolve_key` keeps one the partition takes).
CREATE FUNCTION pg_temp.typedpg_bound_variants(parent oid, child oid, strategy "char", keys int2[])
RETURNS jsonb
LANGUAGE plpgsql STABLE SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    bound text := pg_get_expr((SELECT relpartbound FROM pg_class WHERE oid = child), child);
    m text[];
    lo text[];
    hi text[];
    lits text[];
    a record;
    i int := 0;
    cands text[];
    inside jsonb := '{}';
    nulls jsonb := '{}';
    outside jsonb := '{}';
    sib record;
    l text;
    has_null bool := false;
BEGIN
    IF bound = 'DEFAULT' THEN
        FOR a IN SELECT k.ord, t.attname, t.atttypid, t.atttypmod
                 FROM unnest(keys) WITH ORDINALITY AS k(attnum, ord)
                 JOIN pg_attribute t ON t.attrelid = parent AND t.attnum = k.attnum
                 ORDER BY k.ord
        LOOP
            nulls := nulls || jsonb_build_object(a.attname,
                jsonb_build_array(format('NULL::%s', format_type(a.atttypid, a.atttypmod))));
            cands := '{}';
            FOR sib IN SELECT pg_get_expr(c.relpartbound, c.oid) AS b
                       FROM pg_inherits h JOIN pg_class c ON c.oid = h.inhrelid
                       WHERE h.inhparent = parent AND c.oid <> child
                       ORDER BY c.oid
            LOOP
                m := regexp_match(sib.b, '^FOR VALUES FROM \((.*)\) TO \((.*)\)$');
                IF m IS NOT NULL THEN
                    lits := ARRAY[(pg_temp.typedpg_bound_literals(m[1]))[a.ord],
                                  (pg_temp.typedpg_bound_literals(m[2]))[a.ord]];
                ELSE
                    lits := pg_temp.typedpg_bound_literals(
                        (regexp_match(sib.b, '^FOR VALUES IN \((.*)\)$'))[1]);
                END IF;
                FOREACH l IN ARRAY lits LOOP
                    cands := cands || pg_temp.typedpg_bound_exprs(l, a.atttypid, a.atttypmod, true);
                END LOOP;
            END LOOP;
            cands := cands
                || ARRAY(SELECT format('(%s)::%s', e, format_type(a.atttypid, a.atttypmod))
                         FROM unnest(pg_temp.typedpg_extremes(a.atttypid)) AS e)
                || coalesce(pg_temp.typedpg_sample(a.atttypid, 1), 'NULL')
                || coalesce(pg_temp.typedpg_sample(a.atttypid, 2), 'NULL');
            outside := outside || jsonb_build_object(a.attname, to_jsonb(cands[1:48]));
        END LOOP;
        RETURN jsonb_build_array(nulls, outside);
    END IF;
    IF strategy = 'l' THEN
        lits := pg_temp.typedpg_bound_literals((regexp_match(bound, '^FOR VALUES IN \((.*)\)$'))[1]);
        SELECT t.attname, t.atttypid, t.atttypmod INTO a
        FROM pg_attribute t WHERE t.attrelid = parent AND t.attnum = keys[1];
        cands := '{}';
        FOREACH l IN ARRAY lits LOOP
            has_null := has_null OR upper(l) = 'NULL';
            cands := cands || pg_temp.typedpg_bound_exprs(l, a.atttypid, a.atttypmod, false);
        END LOOP;
        RETURN (CASE WHEN cardinality(cands) > 0
                     THEN jsonb_build_array(jsonb_build_object(a.attname, to_jsonb(cands)))
                     ELSE '[]' END)
            || (CASE WHEN has_null
                     THEN jsonb_build_array(jsonb_build_object(a.attname, jsonb_build_array(
                              format('NULL::%s', format_type(a.atttypid, a.atttypmod)))))
                     ELSE '[]' END);
    END IF;
    m := regexp_match(bound, '^FOR VALUES FROM \((.*)\) TO \((.*)\)$');
    IF m IS NULL THEN
        RETURN '[]';
    END IF;
    lo := pg_temp.typedpg_bound_literals(m[1]);
    hi := pg_temp.typedpg_bound_literals(m[2]);
    FOR a IN SELECT k.ord, t.attname, t.atttypid, t.atttypmod
             FROM unnest(keys) WITH ORDINALITY AS k(attnum, ord)
             JOIN pg_attribute t ON t.attrelid = parent AND t.attnum = k.attnum
             ORDER BY k.ord
    LOOP
        -- The lower bound is inclusive: its value is in the partition
        -- (with the next columns' lower values); then its neighbours and
        -- the upper bound's, for more than one row of a unique key.
        cands := pg_temp.typedpg_bound_exprs(lo[a.ord], a.atttypid, a.atttypmod, false)
            || pg_temp.typedpg_bound_exprs(lo[a.ord], a.atttypid, a.atttypmod, true)
            || pg_temp.typedpg_bound_exprs(hi[a.ord], a.atttypid, a.atttypmod, true);
        IF lo[a.ord] = 'MINVALUE' OR cardinality(cands) = 0 THEN
            cands := cands
                || ARRAY(SELECT format('(%s)::%s', e, format_type(a.atttypid, a.atttypmod))
                         FROM unnest(pg_temp.typedpg_extremes(a.atttypid)) AS e)
                || coalesce(pg_temp.typedpg_sample(a.atttypid, 1), 'NULL')
                || coalesce(pg_temp.typedpg_sample(a.atttypid, 2), 'NULL');
        END IF;
        inside := inside || jsonb_build_object(a.attname, to_jsonb(cands));
    END LOOP;
    RETURN jsonb_build_array(inside);
END
$fn$;

-- Up to 4 assignments of `variant`'s key columns (see
-- `typedpg_bound_variants`) that `target`'s partition constraint (its
-- ancestors' bounds included) accepts, its other columns NULL: for each
-- i, the i-th candidate of every column, the distinct ones that fit (the
-- first one when none does: the INSERT then fails and says why). The
-- columns as `target`'s attnums; `vals` one row per assignment.
CREATE FUNCTION pg_temp.typedpg_resolve_key(target oid, variant jsonb,
                                           OUT atts int[], OUT vals text[])
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    def text := pg_get_partition_constraintdef(target);
    n int;
    j int;
    a record;
    c jsonb;
    sel text[];
    ok bool;
    tuple text[];
    canon text;
    seen text[] := '{}';
    first text[];
BEGIN
    atts := '{}';
    vals := '{}';
    SELECT coalesce(max(jsonb_array_length(value)), 0) INTO n FROM jsonb_each(variant);
    FOR j IN 0 .. n - 1 LOOP
        atts := '{}';
        tuple := '{}';
        sel := '{}';
        FOR a IN SELECT attnum, attname, atttypid, atttypmod FROM pg_attribute
                 WHERE attrelid = target AND attnum > 0 AND NOT attisdropped
                 ORDER BY attnum
        LOOP
            c := variant -> a.attname::text;
            IF c IS NULL THEN
                sel := sel || format('NULL::%s AS %I', format_type(a.atttypid, a.atttypmod), a.attname);
            ELSE
                atts := atts || a.attnum::int;
                tuple := tuple || (c ->> least(j, jsonb_array_length(c) - 1));
                sel := sel || format('%s AS %I', tuple[cardinality(tuple)], a.attname);
            END IF;
        END LOOP;
        IF j = 0 THEN
            first := tuple;
        END IF;
        BEGIN
            EXECUTE format('SELECT (%s) IS NOT FALSE, t::text FROM (SELECT %s) AS t',
                           coalesce(def, 'true'), array_to_string(sel, ', '))
            INTO ok, canon;
        EXCEPTION WHEN others THEN
            ok := false;
        END;
        CONTINUE WHEN NOT ok OR canon = ANY (seen);
        seen := seen || canon;
        vals := vals || ARRAY[tuple];
        EXIT WHEN cardinality(seen) >= 4;
    END LOOP;
    IF cardinality(seen) = 0 AND first IS NOT NULL THEN
        vals := ARRAY[first];
    END IF;
END
$fn$;

-- The `i`-th key assignment of a target's `vals` (see `typedpg_targets`),
-- none for a target without.
CREATE FUNCTION pg_temp.typedpg_key(vals text[], i int)
RETURNS text[]
LANGUAGE sql IMMUTABLE SET search_path = pg_catalog, pg_temp AS $fn$
    SELECT CASE WHEN coalesce(array_ndims(vals), 0) < 2 THEN '{}'::text[]
                ELSE ARRAY(SELECT unnest(vals[i:i])) END
$fn$;

-- How many key assignments a target's `vals` holds (1 without any).
CREATE FUNCTION pg_temp.typedpg_keys(vals text[])
RETURNS int
LANGUAGE sql IMMUTABLE SET search_path = pg_catalog, pg_temp AS $fn$
    SELECT CASE WHEN coalesce(array_ndims(vals), 0) < 2 THEN 1 ELSE array_length(vals, 1) END
$fn$;

-- What `typedpg_seed` inserts into: every user table that is no partition
-- — a foreign one included, which it reports as not seedable — and, for a
-- partitioned one whose partitions (or theirs) are by RANGE or LIST of
-- columns, each partition at the deepest such level instead, once per key
-- `typedpg_bound_variants` gives it: rows inserted through the root would
-- find no partition unless a sample value happened to fall in a bound.
-- HASH levels (and expression keys) below are left to the routing, as a
-- table with HASH levels only is. `atts` / `vals`: the key columns
-- (`rel`'s attnums) and, a row each, the assignments of them to try in
-- turn (`typedpg_key`); `tree`: `rel` and every partition under it,
-- the relations it leaves empty when no row goes in.
CREATE FUNCTION pg_temp.typedpg_targets()
RETURNS TABLE (rel oid, atts int[], vals text[], tree oid[])
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    r record;
    leaf oid;
    path oid[];
    i int;
    k int;
    pt record;
    v jsonb;
    levels jsonb;
    target oid;
    combo jsonb;
    combos jsonb[];
    base jsonb;
    seen text[];
    key text;
BEGIN
    FOR r IN SELECT cl.oid, cl.relkind FROM pg_class cl JOIN pg_namespace n ON n.oid = cl.relnamespace
             WHERE cl.relkind IN ('r', 'p', 'f') AND NOT cl.relispartition
               AND cl.relpersistence <> 't'
               AND n.nspname NOT IN ('pg_catalog', 'information_schema')
               AND n.nspname NOT LIKE 'pg\_toast%'
             ORDER BY cl.oid
    LOOP
        seen := '{}';
        IF r.relkind = 'p' THEN
            FOR leaf IN SELECT relid FROM pg_partition_tree(r.oid) WHERE isleaf ORDER BY relid LOOP
                SELECT array_agg(relid ORDER BY o DESC) INTO path
                FROM pg_partition_ancestors(leaf) WITH ORDINALITY AS x(relid, o);
                levels := '[]';
                target := r.oid;
                FOR i IN 1 .. cardinality(path) - 1 LOOP
                    SELECT partstrat, string_to_array(partattrs::text, ' ')::int2[] AS keys INTO pt
                    FROM pg_partitioned_table WHERE partrelid = path[i];
                    CONTINUE WHEN pt.partstrat NOT IN ('l', 'r') OR 0 = ANY (pt.keys);
                    v := pg_temp.typedpg_bound_variants(path[i], path[i + 1], pt.partstrat, pt.keys);
                    CONTINUE WHEN jsonb_array_length(v) = 0;
                    levels := levels || jsonb_build_array(v);
                    target := path[i + 1];
                END LOOP;
                -- Every level's first key, then each other key of a level
                -- with the others' first.
                base := '{}';
                FOR i IN 0 .. jsonb_array_length(levels) - 1 LOOP
                    base := base || (levels -> i -> 0);
                END LOOP;
                combos := ARRAY[base];
                FOR i IN 0 .. jsonb_array_length(levels) - 1 LOOP
                    FOR k IN 1 .. jsonb_array_length(levels -> i) - 1 LOOP
                        combos := combos || (base || (levels -> i -> k));
                    END LOOP;
                END LOOP;
                FOREACH combo IN ARRAY combos LOOP
                    rel := target;
                    SELECT x.atts, x.vals INTO atts, vals
                    FROM pg_temp.typedpg_resolve_key(target, combo) x;
                    key := format('%s %s %s', rel, atts, vals);
                    CONTINUE WHEN key = ANY (seen);
                    seen := seen || key;
                    SELECT array_agg(relid ORDER BY relid) INTO tree FROM pg_partition_tree(target);
                    RETURN NEXT;
                END LOOP;
            END LOOP;
        END IF;
        IF cardinality(seen) = 0 THEN
            -- A table, a foreign table, or a partitioned one without
            -- partitions (the INSERT fails and says so).
            rel := r.oid;
            atts := '{}';
            vals := '{}';
            SELECT coalesce(array_agg(relid ORDER BY relid), ARRAY[r.oid]) INTO tree
            FROM pg_partition_tree(r.oid);
            RETURN NEXT;
        END IF;
    END LOOP;
END
$fn$;

-- The INSERT that seeds one row of `rel`, or NULL when a NOT NULL column
-- has no usable value. `null_nullable` leaves nullable columns NULL;
-- `use_defaults` leaves columns with a default to it (NOT NULL ones always,
-- nullable ones only under `null_nullable`). Columns `over_atts`, when
-- given, take the expressions `over_vals` (in the same order) instead.
CREATE FUNCTION pg_temp.typedpg_insert_sql(rel oid, variant int, null_nullable bool, use_defaults bool,
                                           over_atts int[] DEFAULT '{}', over_vals text[] DEFAULT '{}')
RETURNS text
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    a record;
    fk record;
    cols text[] := '{}';
    vals text[] := '{}';
    must_fill bool;
    v text;
    pos int;
BEGIN
    FOR a IN SELECT attnum, attname, atttypid, attnotnull, atthasdef, attidentity, attgenerated
             FROM pg_attribute
             WHERE attrelid = rel AND attnum > 0 AND NOT attisdropped
             ORDER BY attnum
    LOOP
        CONTINUE WHEN a.attgenerated <> '' OR a.attidentity = 'a';
        IF a.attnum = ANY (over_atts) THEN
            cols := cols || quote_ident(a.attname);
            vals := vals || over_vals[array_position(over_atts, a.attnum::int)];
            CONTINUE;
        END IF;
        must_fill := a.attnotnull OR pg_temp.typedpg_type_not_null(a.atttypid);
        IF use_defaults AND (a.atthasdef OR a.attidentity = 'd')
           AND (must_fill OR null_nullable) THEN
            CONTINUE;
        END IF;
        SELECT c.conkey, c.confkey, c.confrelid INTO fk
        FROM pg_constraint c
        WHERE c.conrelid = rel AND c.contype = 'f' AND a.attnum = ANY (c.conkey)
        ORDER BY c.oid LIMIT 1;
        IF FOUND THEN
            IF NOT must_fill AND (null_nullable OR cardinality(fk.conkey) > 1) THEN
                v := 'NULL';
            ELSE
                pos := array_position(fk.conkey, a.attnum);
                -- A foreign key references the table's own rows (the RI
                -- check reads ONLY it), but a partitioned table's partitions'.
                SELECT format('(SELECT %I FROM %s%s ORDER BY %s LIMIT 1)',
                              (SELECT attname FROM pg_attribute
                               WHERE attrelid = fk.confrelid AND attnum = fk.confkey[pos]),
                              CASE WHEN (SELECT relkind FROM pg_class WHERE oid = fk.confrelid) = 'p'
                                   THEN '' ELSE 'ONLY ' END,
                              fk.confrelid::regclass,
                              string_agg(quote_ident(r.attname), ', ' ORDER BY k.ord))
                INTO v
                FROM unnest(fk.confkey) WITH ORDINALITY AS k(attnum, ord)
                JOIN pg_attribute r ON r.attrelid = fk.confrelid AND r.attnum = k.attnum;
            END IF;
        ELSIF NOT must_fill AND null_nullable THEN
            v := 'NULL';
        ELSE
            v := pg_temp.typedpg_sample(a.atttypid, variant);
            IF v IS NULL THEN
                IF must_fill THEN
                    RETURN NULL;
                END IF;
                v := 'NULL';
            END IF;
        END IF;
        cols := cols || quote_ident(a.attname);
        vals := vals || v;
    END LOOP;
    IF cardinality(cols) = 0 THEN
        RETURN format('INSERT INTO %s DEFAULT VALUES', rel::regclass);
    END IF;
    RETURN format('INSERT INTO %s (%s) VALUES (%s)', rel::regclass,
                  array_to_string(cols, ', '), array_to_string(vals, ', '));
END
$fn$;

-- The INSERT of one row of `rel` with the nullable columns in `nulls`
-- NULL and every other column filled with variant `variant`'s sample
-- (foreign keys taking the referenced table's first key). A column of a
-- unique index of integer or text type takes `salt` instead, so several
-- such rows fit. Columns `over_atts`, when given, take the expressions
-- `over_vals` (in the same order) instead of anything else.
CREATE FUNCTION pg_temp.typedpg_pattern_sql(rel oid, variant int, nulls text[], salt int,
                                            over_atts int[] DEFAULT '{}', over_vals text[] DEFAULT '{}')
RETURNS text
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    a record;
    fk record;
    cols text[] := '{}';
    vals text[] := '{}';
    v text;
    pos int;
    is_unique bool;
BEGIN
    FOR a IN SELECT attnum, attname, atttypid, attnotnull, attidentity, attgenerated
             FROM pg_attribute
             WHERE attrelid = rel AND attnum > 0 AND NOT attisdropped
             ORDER BY attnum
    LOOP
        CONTINUE WHEN a.attgenerated <> '' OR a.attidentity = 'a';
        IF a.attnum = ANY (over_atts) THEN
            v := over_vals[array_position(over_atts, a.attnum::int)];
        ELSIF a.attname = ANY (nulls) AND NOT a.attnotnull
           AND NOT pg_temp.typedpg_type_not_null(a.atttypid) THEN
            v := 'NULL';
        ELSE
            SELECT c.conkey, c.confkey, c.confrelid INTO fk
            FROM pg_constraint c
            WHERE c.conrelid = rel AND c.contype = 'f' AND a.attnum = ANY (c.conkey)
            ORDER BY c.oid LIMIT 1;
            SELECT EXISTS (
                SELECT 1 FROM pg_index i
                WHERE i.indrelid = rel AND i.indisunique AND a.attnum = ANY (i.indkey)
            ) INTO is_unique;
            IF FOUND AND fk.conkey IS NOT NULL THEN
                pos := array_position(fk.conkey, a.attnum);
                -- A foreign key references the table's own rows (the RI
                -- check reads ONLY it), but a partitioned table's partitions'.
                SELECT format('(SELECT %I FROM %s%s ORDER BY %s LIMIT 1)',
                              (SELECT attname FROM pg_attribute
                               WHERE attrelid = fk.confrelid AND attnum = fk.confkey[pos]),
                              CASE WHEN (SELECT relkind FROM pg_class WHERE oid = fk.confrelid) = 'p'
                                   THEN '' ELSE 'ONLY ' END,
                              fk.confrelid::regclass,
                              string_agg(quote_ident(r.attname), ', ' ORDER BY k.ord))
                INTO v
                FROM unnest(fk.confkey) WITH ORDINALITY AS k(attnum, ord)
                JOIN pg_attribute r ON r.attrelid = fk.confrelid AND r.attnum = k.attnum;
            ELSIF is_unique AND a.atttypid IN ('int2'::regtype, 'int4'::regtype, 'int8'::regtype,
                                                'numeric'::regtype) THEN
                v := salt::text;
            ELSIF is_unique AND a.atttypid IN ('text'::regtype, 'varchar'::regtype) THEN
                v := quote_literal('u' || salt);
            ELSE
                v := pg_temp.typedpg_sample(a.atttypid, variant);
                IF v IS NULL THEN
                    RETURN NULL;
                END IF;
            END IF;
        END IF;
        cols := cols || quote_ident(a.attname);
        vals := vals || v;
    END LOOP;
    IF cardinality(cols) = 0 THEN
        RETURN NULL;
    END IF;
    RETURN format('INSERT INTO %s (%s) VALUES (%s)', rel::regclass,
                  array_to_string(cols, ', '), array_to_string(vals, ', '));
END
$fn$;

-- Mode 3 of `typedpg_seed`: up to 8 mixed rows per table with a CHECK
-- constraint (one without is covered by modes 1 and 2's extremes).
CREATE FUNCTION pg_temp.typedpg_seed_mixed()
RETURNS TABLE (kind text, detail text)
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    r oid;
    nullable text[];
    c text;
    variant int;
    nset text[];
    stmt text;
    salt int := 1000;
    added int;
    k int;
    q int;
    tg record;
BEGIN
    FOR tg IN SELECT t.* FROM pg_temp.typedpg_targets() t JOIN pg_class cl ON cl.oid = t.rel
              WHERE cl.relkind <> 'f'
                AND EXISTS (SELECT 1 FROM pg_constraint k
                            WHERE k.conrelid = cl.oid AND k.contype = 'c')
    LOOP
        r := tg.rel;
        SELECT coalesce(array_agg(attname ORDER BY attnum), '{}') INTO nullable
        FROM pg_attribute
        WHERE attrelid = r AND attnum > 0 AND NOT attisdropped AND NOT attnotnull
          AND attgenerated = '' AND attidentity = ''
          AND NOT pg_temp.typedpg_type_not_null(atttypid);
        CONTINUE WHEN cardinality(nullable) = 0;
        added := 0;
        <<patterns>>
        FOR variant IN 1 .. 2 LOOP
            FOREACH c IN ARRAY nullable LOOP
                FOR k IN 1 .. 2 LOOP
                    nset := CASE k WHEN 1 THEN array_remove(nullable, c) ELSE ARRAY[c] END;
                    salt := salt + 1;
                    -- The first of the partition's keys that goes in.
                    FOR q IN 1 .. pg_temp.typedpg_keys(tg.vals) LOOP
                        stmt := pg_temp.typedpg_pattern_sql(r, variant, nset, salt, tg.atts,
                                                            pg_temp.typedpg_key(tg.vals, q));
                        CONTINUE WHEN stmt IS NULL;
                        BEGIN
                            EXECUTE stmt;
                            added := added + 1;
                            kind := 'insert';
                            detail := stmt;
                            RETURN NEXT;
                            EXIT;
                        EXCEPTION WHEN others THEN
                            NULL;
                        END;
                    END LOOP;
                    EXIT patterns WHEN added >= 8;
                END LOOP;
            END LOOP;
        END LOOP;
    END LOOP;
END
$fn$;

-- The literals in the CHECK constraints on column `att` of `rel` and in
-- those of the domains its type `typ` is (string constants unquoted,
-- numbers as written).
CREATE FUNCTION pg_temp.typedpg_check_literals(rel oid, att int, typ oid)
RETURNS text[]
LANGUAGE sql STABLE SET search_path = pg_catalog, pg_temp AS $fn$
    WITH RECURSIVE d(oid, base) AS (
        SELECT oid, typbasetype FROM pg_type WHERE oid = typ
        UNION ALL
        SELECT t.oid, t.typbasetype FROM pg_type t JOIN d ON t.oid = d.base
    ), defs AS (
        SELECT pg_get_constraintdef(c.oid) AS def FROM pg_constraint c
        WHERE c.contype = 'c'
          AND ((c.conrelid = rel AND att = ANY (c.conkey))
               OR c.contypid IN (SELECT oid FROM d WHERE base <> 0))
    )
    SELECT coalesce(array_agg(DISTINCT lit), '{}') FROM (
        SELECT coalesce(replace(m[1], '''''', ''''), m[2]) AS lit
        FROM defs,
             regexp_matches(def, '''((?:[^'']|'''')*)''|(?<![[:alnum:]_.$])(-?[0-9]+(?:\.[0-9]+)?(?:[eE][-+]?[0-9]+)?)', 'g') AS m
    ) s
    WHERE lit IS NOT NULL
$fn$;

-- Expressions for the value `lit` and its neighbours in the base type
-- `base`: b - 1, b, b + 1 of a number (and b ± 0.001 of a non-integer
-- one); b ± one day and one microsecond of a date / time; b ± one
-- microsecond of an interval. An expression `lit` can't be read as fails
-- at evaluation and is dropped by the caller.
CREATE FUNCTION pg_temp.typedpg_near(lit text, base oid)
RETURNS text[]
LANGUAGE plpgsql STABLE SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    t pg_type;
    tname text := format_type(base, NULL);
    out text[] := ARRAY[quote_literal(lit)];
BEGIN
    SELECT * INTO t FROM pg_type WHERE oid = base;
    IF t.typcategory = 'N' AND lit ~ '^-?[0-9]+(\.[0-9]+)?([eE][-+]?[0-9]+)?$' THEN
        out := out || format('(%L::numeric - 1)', lit) || format('(%L::numeric + 1)', lit);
        IF t.typname IN ('numeric', 'float4', 'float8') THEN
            out := out || format('(%L::numeric - 0.001)', lit) || format('(%L::numeric + 0.001)', lit);
        END IF;
    ELSIF t.typcategory = 'D' THEN
        out := out
            || format('(%L::%s - interval ''1 day'')', lit, tname)
            || format('(%L::%s + interval ''1 day'')', lit, tname)
            || format('(%L::%s - interval ''1 microsecond'')', lit, tname)
            || format('(%L::%s + interval ''1 microsecond'')', lit, tname);
    ELSIF t.typcategory = 'T' THEN
        out := out
            || format('(%L::interval - interval ''1 microsecond'')', lit)
            || format('(%L::interval + interval ''1 microsecond'')', lit);
    END IF;
    RETURN out;
END
$fn$;

-- The special values of the base type `base`: an integer's extremes, a
-- number's NaN and infinities, a date's or timestamp's infinities, the
-- empty string.
CREATE FUNCTION pg_temp.typedpg_extremes(base oid)
RETURNS text[]
LANGUAGE sql STABLE SET search_path = pg_catalog, pg_temp AS $fn$
    SELECT coalesce(array_agg(quote_literal(v)), '{}') FROM unnest(
        CASE (SELECT typname FROM pg_type WHERE oid = base AND typnamespace = 'pg_catalog'::regnamespace)
            WHEN 'int2' THEN '{-32768,32767,0,-1}'::text[]
            WHEN 'int4' THEN '{-2147483648,2147483647,0,-1}'
            WHEN 'int8' THEN '{-9223372036854775808,9223372036854775807,0,-1}'
            WHEN 'numeric' THEN '{NaN,Infinity,-Infinity,0,-1,0.5}'
            WHEN 'float4' THEN '{NaN,Infinity,-Infinity,-0,0}'
            WHEN 'float8' THEN '{NaN,Infinity,-Infinity,-0,0}'
            WHEN 'date' THEN '{infinity,-infinity,1970-01-01}'
            WHEN 'timestamp' THEN '{infinity,-infinity,1970-01-01}'
            WHEN 'timestamptz' THEN '{infinity,-infinity,1970-01-01}'
            WHEN 'interval' THEN '{infinity,-infinity,0}'
            WHEN 'text' THEN '{"", " "}'
            WHEN 'varchar' THEN '{"", " "}'
            WHEN 'bpchar' THEN '{"", " "}'
            ELSE '{}'
        END) AS v
$fn$;

-- Modes 4 and 5 of `typedpg_seed`: rows of every table that hold the
-- values a refinement may depend on in one column, the other columns
-- filled as in mode 2. Mode 4 (`bounds`) takes, per column, the literals
-- of its CHECK constraints and its domains' and their neighbours, every
-- label of an enum, and the query's own literals `lits` (with their
-- neighbours); mode 5 (`extremes`) the type's special values. A value
-- the column's type or domain rejects is dropped, a row a constraint
-- rejects skipped. Columns take turns (each one's first value, then each
-- one's second, …), up to `per_table` rows per table; the other columns
-- keep the values of the first row that went in.
CREATE FUNCTION pg_temp.typedpg_seed_values(mode int, lits text[])
RETURNS TABLE (kind text, detail text)
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    per_table int := CASE WHEN mode = 4 THEN 32 ELSE 16 END;
    per_column int := 12;
    r oid;
    a record;
    base oid;
    tname text;
    exprs text[];
    own int;
    e text;
    j int;
    canon text;
    seen text[];
    cand_att int[];
    cand_rank int[];
    cand_val text[];
    i int;
    stmt text;
    salt int := 2000;
    added int;
    l text;
    base_atts int[];
    base_vals text[];
    base_ok bool;
    retry int[];
    queue int[];
    q int;
    checks text[];
    probe_att int[];
    probe_val text[];
    atts int[];
    vals text[];
    k int;
    p int;
    tg record;
BEGIN
    FOR tg IN SELECT t.* FROM pg_temp.typedpg_targets() t JOIN pg_class cl ON cl.oid = t.rel
              WHERE cl.relkind <> 'f'
    LOOP
        r := tg.rel;
        cand_att := '{}';
        cand_rank := '{}';
        cand_val := '{}';
        probe_att := '{}';
        probe_val := '{}';
        FOR a IN SELECT attnum, atttypid FROM pg_attribute
                 WHERE attrelid = r AND attnum > 0 AND NOT attisdropped
                   AND attgenerated = '' AND attidentity <> 'a'
                   AND NOT EXISTS (SELECT 1 FROM pg_constraint c
                                   WHERE c.conrelid = r AND c.contype = 'f'
                                     AND attnum = ANY (c.conkey))
                 ORDER BY attnum
        LOOP
            base := NULL;
            WITH RECURSIVE d(oid, b) AS (
                SELECT oid, typbasetype FROM pg_type WHERE oid = a.atttypid
                UNION ALL
                SELECT t.oid, t.typbasetype FROM pg_type t JOIN d ON t.oid = d.b
            )
            SELECT oid INTO base FROM d WHERE b = 0;
            CONTINUE WHEN base IS NULL;
            tname := format_type(a.atttypid, NULL);
            exprs := '{}';
            checks := pg_temp.typedpg_check_literals(r, a.attnum, a.atttypid);
            FOREACH l IN ARRAY checks LOOP
                probe_att := probe_att || a.attnum::int;
                probe_val := probe_val || format('%L::%s', l, tname);
            END LOOP;
            IF mode = 4 THEN
                SELECT coalesce(array_agg(quote_literal(enumlabel) ORDER BY enumsortorder), '{}')
                INTO exprs FROM pg_enum WHERE enumtypid = base;
                FOREACH l IN ARRAY checks LOOP
                    exprs := exprs || pg_temp.typedpg_near(l, base);
                END LOOP;
                -- The column's own values come before the query's.
                own := cardinality(exprs);
                FOREACH l IN ARRAY lits LOOP
                    exprs := exprs || pg_temp.typedpg_near(l, base);
                END LOOP;
            ELSE
                exprs := pg_temp.typedpg_extremes(base);
                own := cardinality(exprs);
            END IF;
            seen := '{}';
            FOR j IN 1 .. coalesce(cardinality(exprs), 0) LOOP
                EXIT WHEN cardinality(seen) >= per_column;
                e := exprs[j];
                BEGIN
                    EXECUTE format('SELECT ((%s)::%s)::text', e, tname) INTO canon;
                EXCEPTION WHEN others THEN
                    CONTINUE;
                END;
                CONTINUE WHEN canon IS NULL OR canon = ANY (seen);
                seen := seen || canon;
                cand_att := cand_att || a.attnum::int;
                cand_rank := cand_rank || (cardinality(seen) + CASE WHEN j > own THEN 1000 ELSE 0 END);
                cand_val := cand_val || format('%L::%s', canon, tname);
            END LOOP;
        END LOOP;
        CONTINUE WHEN cardinality(cand_att) = 0;
        added := 0;
        -- A partition's key keeps a value its bound takes.
        base_atts := tg.atts;
        base_vals := pg_temp.typedpg_key(tg.vals, 1);
        base_ok := false;
        retry := '{}';
        SELECT array_agg(s ORDER BY cand_rank[s], cand_att[s]) INTO queue
        FROM generate_subscripts(cand_att, 1) AS s;
        -- The mode 2 values of the other columns may be what a CHECK
        -- rejects (`d >= '2020-01-01'`): find a base the next rows vary one
        -- column of — the mode 2 row itself, or it with one column taking
        -- a literal of its CHECKs — by inserting it and rolling it back.
        <<probes>>
        FOR p IN 0 .. pg_temp.typedpg_keys(tg.vals) * (cardinality(probe_att) + 1) - 1 LOOP
            j := p % (cardinality(probe_att) + 1);
            atts := tg.atts;
            vals := pg_temp.typedpg_key(tg.vals, p / (cardinality(probe_att) + 1) + 1);
            IF j > 0 THEN
                k := array_position(atts, probe_att[j]);
                IF k IS NULL THEN
                    atts := atts || probe_att[j];
                    vals := vals || probe_val[j];
                ELSE
                    vals[k] := probe_val[j];
                END IF;
            END IF;
            stmt := pg_temp.typedpg_pattern_sql(r, 2, '{}', salt, atts, vals);
            CONTINUE WHEN stmt IS NULL;
            BEGIN
                EXECUTE stmt;
                RAISE EXCEPTION 'probe' USING ERRCODE = 'TPGOK';
            EXCEPTION
                WHEN SQLSTATE 'TPGOK' THEN
                    base_ok := true;
                    base_atts := atts;
                    base_vals := vals;
                WHEN others THEN
                    NULL;
            END;
            EXIT probes WHEN base_ok;
        END LOOP;
        -- Otherwise the first row that goes in becomes the base, and the
        -- candidates tried before it are tried again right away.
        q := 0;
        WHILE q < cardinality(queue) AND added < per_table LOOP
            q := q + 1;
            i := queue[q];
            atts := base_atts;
            vals := base_vals;
            k := array_position(atts, cand_att[i]);
            IF k IS NULL THEN
                atts := atts || cand_att[i];
                vals := vals || cand_val[i];
            ELSIF vals[k] = cand_val[i] THEN
                CONTINUE;
            ELSE
                vals[k] := cand_val[i];
            END IF;
            salt := salt + 1;
            stmt := pg_temp.typedpg_pattern_sql(r, 2, '{}', salt, atts, vals);
            CONTINUE WHEN stmt IS NULL;
            BEGIN
                EXECUTE stmt;
                added := added + 1;
                kind := 'insert';
                detail := stmt;
                RETURN NEXT;
                IF NOT base_ok THEN
                    base_ok := true;
                    base_atts := atts;
                    base_vals := vals;
                    queue := queue[1:q] || retry || queue[q + 1:];
                END IF;
            EXCEPTION WHEN others THEN
                IF NOT base_ok THEN
                    retry := retry || i;
                END IF;
            END;
        END LOOP;
    END LOOP;
END
$fn$;

CREATE FUNCTION pg_temp.typedpg_seed(mode int, lits text[] DEFAULT '{}')
RETURNS TABLE (kind text, detail text)
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $fn$
DECLARE
    t_rel oid[];
    t_atts text[];
    t_vals text[];
    t_tree text[];
    pending int[] := '{}';
    still int[] := '{}';
    t int;
    progress bool;
    errs jsonb := '{}';
    attempts bool[][];
    i int;
    a int;
    stmt text;
    done bool;
    filled oid[] := '{}';
    reported oid[] := '{}';
    o oid;
BEGIN
    IF mode = 3 THEN
        RETURN QUERY SELECT * FROM pg_temp.typedpg_seed_mixed();
        RETURN;
    END IF;
    IF mode IN (4, 5) THEN
        RETURN QUERY SELECT * FROM pg_temp.typedpg_seed_values(mode, lits);
        RETURN;
    END IF;
    SELECT coalesce(array_agg(x.rel ORDER BY x.o), '{}'), coalesce(array_agg(x.atts::text ORDER BY x.o), '{}'),
           coalesce(array_agg(x.vals::text ORDER BY x.o), '{}'), coalesce(array_agg(x.tree::text ORDER BY x.o), '{}')
    INTO t_rel, t_atts, t_vals, t_tree
    FROM pg_temp.typedpg_targets() WITH ORDINALITY AS x(rel, atts, vals, tree, o);
    FOR t IN 1 .. cardinality(t_rel) LOOP
        IF (SELECT relkind FROM pg_class WHERE oid = t_rel[t]) = 'f' THEN
            -- Its rows are another server's: nothing to insert here.
            errs := errs || jsonb_build_object(t::text, 'foreign table: not seedable');
            still := still || t;
        ELSE
            pending := pending || t;
        END IF;
    END LOOP;
    -- (null_nullable, use_defaults), in order of preference.
    attempts := CASE WHEN mode = 1
        THEN ARRAY[[true, true], [false, true], [false, false]]
        ELSE ARRAY[[false, true], [false, false]]
    END;
    LOOP
        EXIT WHEN cardinality(pending) = 0;
        progress := false;
        FOREACH t IN ARRAY pending LOOP
            done := false;
            -- Each attempt with each of a partition's keys in turn (one a
            -- unique key's previous row holds is taken).
            FOR i IN 1 .. array_length(attempts, 1) * pg_temp.typedpg_keys(t_vals[t]::text[]) LOOP
                a := (i - 1) / pg_temp.typedpg_keys(t_vals[t]::text[]) + 1;
                stmt := pg_temp.typedpg_insert_sql(t_rel[t], mode, attempts[a][1], attempts[a][2],
                    t_atts[t]::int[],
                    pg_temp.typedpg_key(t_vals[t]::text[], (i - 1) % pg_temp.typedpg_keys(t_vals[t]::text[]) + 1));
                IF stmt IS NULL THEN
                    errs := errs || jsonb_build_object(t::text, coalesce(errs ->> t::text,
                        'a NOT NULL column has a type with no sample value'));
                    CONTINUE;
                END IF;
                BEGIN
                    EXECUTE stmt;
                    done := true;
                EXCEPTION WHEN others THEN
                    errs := errs || jsonb_build_object(t::text, coalesce(errs ->> t::text, SQLERRM));
                END;
                EXIT WHEN done;
            END LOOP;
            IF done THEN
                kind := 'insert';
                detail := stmt;
                RETURN NEXT;
                progress := true;
                filled := filled || t_rel[t];
                errs := errs - t::text;
            ELSE
                still := still || t;
            END IF;
        END LOOP;
        EXIT WHEN NOT progress;
        pending := ARRAY(SELECT x FROM unnest(still) AS x
                         WHERE (SELECT relkind FROM pg_class WHERE oid = t_rel[x]) <> 'f');
        still := ARRAY(SELECT x FROM unnest(still) AS x
                       WHERE (SELECT relkind FROM pg_class WHERE oid = t_rel[x]) = 'f');
    END LOOP;
    -- A relation is left empty when none of its keys went in: once, with
    -- the error of its first key's first attempt, and (`unseeded`) the
    -- OIDs of it and of every partition under it.
    FOREACH t IN ARRAY still LOOP
        CONTINUE WHEN t_rel[t] = ANY (filled) OR t_rel[t] = ANY (reported);
        reported := reported || t_rel[t];
        kind := 'skip';
        detail := format('%s: %s', t_rel[t]::regclass, errs ->> t::text);
        RETURN NEXT;
        FOREACH o IN ARRAY t_tree[t]::oid[] LOOP
            kind := 'unseeded';
            detail := o::text;
            RETURN NEXT;
        END LOOP;
    END LOOP;
END
$fn$;
