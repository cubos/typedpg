#!/bin/sh
# Import PostgreSQL into typedpg_pg_query/postgres.
#
# Downloads the release named by ../POSTGRES_VERSION, verifies it against
# ../POSTGRES_SHA256, configures it, generates the headers and parsers with
# bison/flex, copies the sources listed in FILES whole (with the private and
# generated headers next to them), generates the built-in catalog tables, the
# stubs for symbols the crate does not carry and the Rust bindings of the node
# structs and PL/pgSQL's structs, and trims postgres/include/ to the headers
# the compiled sources actually use.
#
# Usage: import/import.sh   (no arguments; see README.md for prerequisites)
#
# The work directory lives outside the repository.  The output tree is
# replaced entirely, so removing a file from FILES removes it here too.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
crate=$(cd "$here/.." && pwd)

version=$(cat "$crate/POSTGRES_VERSION")
expected=$(cat "$crate/POSTGRES_SHA256" | tr -d '[:space:]')
case "$version" in
'' | *[!0-9A-Za-z._-]*) echo "import.sh: bad POSTGRES_VERSION: $version" >&2; exit 1 ;;
esac
case "$expected" in
????????????????????????????????????????????????????????????????) ;;
*) echo "import.sh: POSTGRES_SHA256 is not a sha256: $expected" >&2; exit 1 ;;
esac

work=${TMPDIR:-/tmp}/typedpg-import-$version
src=$work/postgresql-$version
out=$crate/postgres
tarball=postgresql-$version.tar.bz2
url=https://ftp.postgresql.org/pub/source/v$version/$tarball

# Reproducible tool output (sort order, linker messages).
LC_ALL=C
export LC_ALL

say() { printf 'import.sh: %s\n' "$*"; }
fail() {
	printf 'import.sh: %s\n' "$*" >&2
	exit 1
}

# The entries of a list file (FILES, FILES.windows, EXTRA_HEADERS): one per
# line, `#` starts a comment, blank lines ignored.  Comments may only appear
# on their own line; no path contains a space.
list() {
	sed -e 's/#.*//' -e 's/[[:space:]]*$//' "$1" | grep -v '^$' || true
}

for tool in bison flex perl python3 gcc make tar curl sha256sum bindgen clang; do
	command -v "$tool" >/dev/null 2>&1 || fail "missing tool: $tool"
done

# --- download and verify ---------------------------------------------------

mkdir -p "$work"
if [ -f "$work/$tarball" ] &&
	[ "$(sha256sum "$work/$tarball" | cut -d' ' -f1)" != "$expected" ]; then
	say "cached $tarball does not match POSTGRES_SHA256; downloading again"
	rm -f "$work/$tarball"
fi
if [ ! -f "$work/$tarball" ]; then
	say "downloading $url"
	curl -sSfL -o "$work/$tarball.part" "$url" || fail "downloading $url"
	mv "$work/$tarball.part" "$work/$tarball"
fi
actual=$(sha256sum "$work/$tarball" | cut -d' ' -f1)
[ "$actual" = "$expected" ] ||
	fail "sha256 mismatch for $tarball: expected $expected, got $actual"

# --- configure and generate ------------------------------------------------

say "extracting $tarball"
rm -rf "$src"
tar -xjf "$work/$tarball" -C "$work"
[ -d "$src" ] || fail "archive did not create $src"

say "configuring (no ICU, readline, compression or SSL)"
(
	cd "$src"
	./configure -q \
		--without-icu --without-readline --without-zlib --without-zstd \
		--without-lz4 --without-openssl >/dev/null
)

say "generating headers and parsers"
make -j "$(nproc)" -s -C "$src/src/backend" generated-headers >/dev/null
make -j "$(nproc)" -s -C "$src/src/backend/utils" fmgr-stamp >/dev/null
make -j "$(nproc)" -s -C "$src/src/backend/parser" gram.c scan.c >/dev/null
make -j "$(nproc)" -s -C "$src/src/backend/utils/adt" \
	jsonpath_gram.c jsonpath_scan.c >/dev/null
make -j "$(nproc)" -s -C "$src/src/common" kwlist_d.h >/dev/null
make -j "$(nproc)" -s -C "$src/src/pl/plpgsql/src" \
	pl_gram.c pl_gram.h plerrcodes.h \
	pl_reserved_kwlist_d.h pl_unreserved_kwlist_d.h >/dev/null

# --- check the input lists before deleting anything ------------------------

for listfile in FILES FILES.windows; do
	while IFS= read -r f; do
		[ -f "$src/$f" ] || fail "$listfile entry not found in the release: $f"
	done <<EOF
$(list "$here/$listfile")
EOF
done

# --- copy the sources ------------------------------------------------------

say "copying sources to ${out#"$crate"/}"
rm -rf "$out"
mkdir -p "$out/typedpg"
printf '%s\n' "$version" >"$out/VERSION"
cp "$src/COPYRIGHT" "$out/COPYRIGHT"

for listfile in FILES FILES.windows; do
	while IFS= read -r f; do
		mkdir -p "$out/$(dirname "$f")"
		cp "$src/$f" "$out/$f"
	done <<EOF
$(list "$here/$listfile")
EOF
done

# Private headers (generated ones included) next to the copied sources:
# gram.h, kwlist_d.h, the nodes *.funcs.c / *.switch.c, ...
{ list "$here/FILES"; list "$here/FILES.windows"; } |
	sed 's|/[^/]*$||' | sort -u >"$work/dirs"
while IFS= read -r d; do
	mkdir -p "$out/$d"
	for f in "$src/$d"/*.h "$src/$d"/*.funcs.c "$src/$d"/*.switch.c; do
		[ -f "$f" ] || continue
		cp "$f" "$out/$d/"
	done
done <"$work/dirs"

# C files the copied sources #include (levenshtein.c, ...).
for listfile in FILES FILES.windows; do
	while IFS= read -r f; do
		d=$(dirname "$f")
		for i in $(sed -n 's/^#include "\([^"/]*\.c\)"/\1/p' "$src/$f"); do
			[ -f "$src/$d/$i" ] || fail "$f includes $i, which does not exist"
			cp "$src/$d/$i" "$out/$d/"
		done
	done <<EOF
$(list "$here/$listfile")
EOF
done

# The whole include tree for now; it is trimmed once the dependency lists are
# known (after the generated C exists).
cp -RL "$src/src/include" "$out/include"

# Replace configure's platform answers with the portable ones: pg_config.h is
# the import machine's (x86_64 Linux, glibc 2.44) plus the committed
# overrides, and pg_config_os.h dispatches to the target's port file instead
# of holding linux.h's contents.
cat "$here/pg_config_overrides.h" >>"$out/include/pg_config.h"
cp "$here/pg_config_os.h" "$out/include/pg_config_os.h"

# --- generated C -----------------------------------------------------------

say "generating built-in catalog tables"
python3 -I "$here/gen_catalog.py" "$src/src/include/catalog/postgres.bki" \
	>"$out/typedpg/builtin_catalog.c"

say "generating time zone names"
python3 -I "$here/gen_timezones.py" "$src/src/timezone" >"$out/typedpg/timezone_data.c"

say "generating stubs"
sh "$here/gen_stubs.sh" >/dev/null

# --- trim include/ to the headers actually used ----------------------------

say "trimming include/"
# FILES.windows is deliberately absent: its sources only build on Windows and
# include Windows SDK headers.  Their platform headers are in EXTRA_HEADERS.
# The paths are relative to the crate, as gcc -MM below prints them.
(
	cd "$crate"
	{
		while IFS= read -r f; do
			printf 'postgres/%s\n' "$f"
		done <<EOF
$(list "$here/FILES")
EOF
		find csrc -type f -name '*.c' | sort
		find postgres/typedpg -type f -name '*.c' | sort
	} >"$work/compile-files"
)

(
	cd "$crate"
	xargs gcc -MM -std=gnu11 -D_GNU_SOURCE \
		-Ipostgres/include \
		-Ipostgres/src/backend/parser \
		-Ipostgres/src/pl/plpgsql/src \
		-Icsrc <"$work/compile-files" >"$work/deps"
) || fail "gcc -MM failed"

tr '\\' ' ' <"$work/deps" | tr ' ' '\n' |
	sed -n 's|^postgres/include/||p' | grep -v '^$' | sort -u >"$work/needed"
list "$here/EXTRA_HEADERS" >>"$work/needed"
grep -v '^$' "$work/needed" | sort -u >"$work/needed.sorted"
mv "$work/needed.sorted" "$work/needed"

full=$work/include-full
rm -rf "$full"
mv "$out/include" "$full"
mkdir -p "$out/include"
while IFS= read -r h; do
	[ -f "$full/$h" ] || fail "header not found in the release: $h"
	mkdir -p "$out/include/$(dirname "$h")"
	cp "$full/$h" "$out/include/$h"
done <"$work/needed"
rm -rf "$full"

# --- Rust bindings of the node structs -------------------------------------

say "generating Rust bindings of the node structs"
cat >"$work/bindings.h" <<'EOF'
#include "postgres.h"
#include "nodes/parsenodes.h"
#include "nodes/primnodes.h"
#include "nodes/value.h"
#include "nodes/pg_list.h"
#include "nodes/bitmapset.h"
#include "nodes/nodes.h"
EOF

# Every node tag's C type, plus the types the tags do not name (the list and
# bitmapset plumbing, and the base Node).  Bindgen pulls in what those
# reference — the enums used by node fields, the typedef aliases — by itself.
{
	sed -n 's/^[[:space:]]*T_\([A-Za-z0-9_]*\)[[:space:]]*=[[:space:]]*[0-9]*,[[:space:]]*$/\1/p' \
		"$out/include/nodes/nodetags.h"
	printf '%s\n' Node NodeTag List ListCell Bitmapset \
		Integer Float Boolean String BitString A_Const
} | LC_ALL=C sort -u >"$work/bindings-types"
types=$(paste -sd'|' "$work/bindings-types")

bindgen "$work/bindings.h" \
	--allowlist-type "^($types)$" \
	--no-layout-tests \
	--no-doc-comments \
	--ctypes-prefix ::core::ffi \
	--use-core \
	--wrap-unsafe-ops \
	--default-enum-style consts \
	-o "$work/bindings.rs" \
	-- -I "$out/include"

# PL/pgSQL's compiled-function structs (plpgsql.h), which src/plpgsql.rs
# converts.  A separate run: plpgsql.h declares the executor's node structs,
# which the node tag list above would otherwise pull in by the hundred.  Only
# the PLpgSQL_* types and what their fields name beyond the node bindings are
# emitted (no recursion); the runtime state the converter never reads is
# opaque (its size and alignment kept, its fields not followed).
say "generating Rust bindings of PL/pgSQL's structs"
cat >"$work/bindings-plpgsql.h" <<'EOF'
#include "postgres.h"
#include "plpgsql.h"
EOF
plpgsql_extra='Size|LocalTransactionId|MemoryContext|MemoryContextData|TupleDesc|TupleDescData|SPIPlanPtr|_SPI_plan|RawParseMode|CachedFunction|TypeCacheEntry|ExpandedRecordHeader|ExpandedRecordFieldInfo|CachedPlanSource|CachedPlan|ExprState'
plpgsql_opaque='PLpgSQL_execstate|PLpgSQL_plugin|PLpgSQL_nsitem|CachedFunction|TypeCacheEntry|ExpandedRecordHeader|ExpandedRecordFieldInfo|CachedPlanSource|CachedPlan|ExprState|TupleDescData|_SPI_plan'

bindgen "$work/bindings-plpgsql.h" \
	--allowlist-type "^(PLpgSQL_.*|$plpgsql_extra)$" \
	--no-recursive-allowlist \
	--opaque-type "^($plpgsql_opaque)$" \
	--no-layout-tests \
	--no-doc-comments \
	--ctypes-prefix ::core::ffi \
	--use-core \
	--wrap-unsafe-ops \
	--default-enum-style consts \
	-o "$work/bindings-plpgsql.rs" \
	-- -I "$out/include" -I "$out/src/pl/plpgsql/src"

# Bindgen's first line names its own version; drop it (and the blank line after
# it) so the output does not change when the tool is upgraded.
{
	printf '// @generated by import/import.sh from PostgreSQL %s headers.\n' "$version"
	printf '// Do not edit; run `import/import.sh`.\n\n'
	awk 'NR == 1 { next } NR == 2 && $0 == "" { next } { print }' "$work/bindings.rs"
	awk 'NR == 1 { next } NR == 2 && $0 == "" { next } { print }' "$work/bindings-plpgsql.rs"
} >"$out/typedpg/bindings.rs"

# --- sanity: no build-machine paths may leak into the imported tree --------

if grep -rlE '(/tmp/|/home/|/nix/store/)' "$out" >"$work/absolute"; then
	cat "$work/absolute" >&2
	fail "absolute build paths leaked into postgres/"
fi

say "done: $out ($(find "$out" -type f | wc -l) files)"
