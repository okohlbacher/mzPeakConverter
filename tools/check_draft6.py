#!/usr/bin/env python3
"""Independent mzPeak conformance gate against a pinned, local spec checkout.

Usage:  check_draft6.py --spec SPEC_DIR [--json FILE] ARCHIVE...

ARCHIVE is a packed ZIP (.mzpeak) or an unpacked directory. Exit 0 when no
archive has errors, 1 when any has, 2 on usage/spec problems. The JSON report
lists, per archive, errors, warnings and counts.

Every check cites the pinned spec text it rests on (SPEC_DIR/docs, SPEC_DIR/schema).
Only MUST-level statements produce errors; SHOULD-level ones produce warnings.

Checked
  spec      every "$ref" in SPEC_DIR/schema/*.json resolves offline against the
            local files (remote main-branch URLs are mapped to the local copy;
            nothing is fetched).
  zip       members STORED (container.md), no ZIP encryption, UTF-8 flag on
            non-ASCII names, local header sane; duplicates -> warning (last wins).
  index     mzpeak_index.json at root, UTF-8, valid against schema/mzpeak_index.json;
            listed members present, names relative (no '..', no absolute path);
            SHA-512 of the raw member bytes equals `checksum` (conformance.md);
            unlisted members -> warning (index-file.md says MUST list,
            conformance.md says extra members MUST NOT cause rejection).
            x-key-space ids unique, x-references resolve (index-file.md).
            Every CURIE prefix in the index and array indices is in cv_list. Used
            vocabularies identify a version without an explicitly floating branch or placeholder.
            column_mapping time units are UO:0000031; mapping paths resolve (warn).
            Imaging profile declares IMS in cv_list.
  parquet   (known Parquet data kinds only) PAR1 file; for every column chunk of
            every non-empty row group: column index, offset index, statistics
            (parquet.md "Index levels", conformance.md).
  metadata  first column `index`: non-null, starts at 0 (spectrum only, spectra.md),
            +1 per row; other facets: first column `source_index` non-null and
            resolving to the entity's index; spectrum `precursor_index`,
            `data_processing_id`, `instrument_configuration_id` FKs when present.
  signal    <entity>_array_index KV present and schema-valid; prefix point|chunk;
            every entry path resolves under the prefix; <entity>_index entry is
            the first child, uint64, MS:1003870/MS:1000522; optional time index
            float64 in UO:0000031; one layout family; chunk_start/end/encoding/
            values exactly once; entity index ascending and resolving to metadata;
            point layout: sorting ranks >=1 lexicographically ascending within an
            entity (nulls skipped, null marking); chunk layout: chunk_start <=
            chunk_end, chunks ascending and non-overlapping; per-entity point
            counts equal number_of_data_points (data_arrays) / number_of_peaks
            (peaks) — point layout, and chunk layout via an untransformed
            chunk_secondary list column.

Optional --obo checks mandatory file-level CV mappings and ancestry of array-index data_type, array_type and unit
terms using local ontology snapshots. Without --obo, no ontology is loaded.

Not checked: table CV-mapping rules and optional file CV-mapping rules,
chunk value decoding (delta/numpress/grid) and parallel
lengths inside chunks, auxiliary arrays, provenance signatures, encryption,
imaging pixel rules beyond the IMS declaration, CURIEs inside Parquet values.

Large files: ZIP members are mmapped and handed to pyarrow as zero-copy
BufferReader slices; table scans read only the needed columns in bounded batches.
"""
import argparse
import hashlib
import json
import mmap
import os
import re
import struct
import sys
import zipfile
from collections import Counter, defaultdict
from pathlib import Path

import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
from jsonschema import Draft7Validator
from referencing import Registry, Resource
from referencing.exceptions import Unresolvable

REMOTE = "https://raw.githubusercontent.com/HUPO-PSI/mzPeak-specification/refs/heads/main/schema/"
PARQUET_KINDS = {"data_arrays", "peaks", "metadata", "scans", "precursors",
                 "selected_ions", "products", "signature"}
SIGNAL_KINDS = {"data_arrays", "peaks"}
CURIE = re.compile(r"^([A-Za-z][A-Za-z0-9_.-]*):\S+$")
CURIE_KEYS = {"accession", "unit", "data_type", "array_type", "transform"}
BATCH = 1 << 16
MAX_MSGS = 20  # per error code; the count is always complete


SIGNAL_TERM_ROOTS = {
    "data_type": "MS:1000518",   # binary data type
    "array_type": "MS:1000513",  # binary data array
    "unit": "UO:0000000",       # includes PSI-MS unit terms linked to the UO root
}


class SignalOntology:
    """The is_a graph of the supplied OBO term stanzas."""

    def __init__(self, paths):
        self.parents = defaultdict(set)
        self.aliases = {}
        self.obsolete = set()
        self.prefixes = set()
        self.ancestors = {}
        for path in paths:
            inside_term = False
            tags = defaultdict(list)
            with Path(path).open(encoding="utf-8-sig") as source:
                for line in source:
                    line = line.strip()
                    if line.startswith("[") and line.endswith("]"):
                        self._record(tags)
                        tags.clear()
                        inside_term = line == "[Term]"
                    elif inside_term:
                        tag, _, value = line.partition(":")
                        if tag in {"id", "alt_id", "is_a", "is_obsolete"} and value.strip():
                            # CURIEs and booleans are one token; comments and qualifiers may follow.
                            token = value.strip().split(maxsplit=1)[0]
                            tags[tag].append(token)
            self._record(tags)

    def _record(self, tags):
        if not tags.get("id"):
            return
        term = tags["id"][0]
        self.parents[term].update(tags["is_a"])
        self.prefixes.add(term.split(":", 1)[0])
        self.aliases.update((alias, term) for alias in tags["alt_id"])
        if "true" in tags["is_obsolete"]:
            self.obsolete.add(term)

    def is_descendant(self, term, root):
        if term not in self.ancestors:
            seen = set()
            pending = list(self.parents[term])
            while pending:
                parent = pending.pop()
                parent = self.aliases.get(parent, parent)
                if parent not in seen:
                    seen.add(parent)
                    pending.extend(self.parents.get(parent, ()))
            self.ancestors[term] = seen
        return root in self.ancestors[term]

    def check_entry(self, entry, member, rep):
        for field, root in SIGNAL_TERM_ROOTS.items():
            value = entry.get(field)
            if not value:
                continue
            term = self.aliases.get(value, value)
            prefix = term.split(":", 1)[0]
            detail = f"{entry['path']} {field}={value}"
            if prefix not in self.prefixes:
                rep.error("cv_ontology_missing", member, f"{detail}: no ontology supplied for {prefix}")
            elif term not in self.parents:
                rep.error("cv_term_unknown", member, f"{detail}: absent from supplied ontology")
            elif term in self.obsolete:
                rep.error("cv_term_obsolete", member, f"{detail}: obsolete term ({term})")
            elif not ((field == "unit" and term == root) or self.is_descendant(term, root)):
                rep.error("cv_term_ancestry", member, f"{detail}: expected a descendant of {root}")

    def check_file_rules(self, index, rules, rep):
        """Apply each mandatory pinned file mapping independently to its actual JSON records."""
        for rule in rules:
            if rule["requirement_level"] != "MUST":
                continue
            scope = rule["scope_path"]
            param_path = rule["cv_element_path"].removeprefix(scope).strip("/").split("/")
            for item, path in _mapping_values(index, scope.strip("/").split("/")):
                accessions = [self.aliases.get(v, v) for v, _ in _mapping_values(item, param_path)
                              if isinstance(v, str)]
                result = []
                rule_id = rule["id"]
                rep.counts[f"file_rule:{rule_id}"] += 1
                for term in rule["cv_terms"]:
                    root = term["term_accession"]
                    if root not in self.parents:
                        rep.error("cv_ontology_missing", "mzpeak_index.json",
                                  f"{rule_id} requires {root} from its declared ontology")
                        break
                    count = sum(
                        v in self.parents and v not in self.obsolete and
                        ((term["use_term"] and v == root) or
                         (term["allow_children"] and self.is_descendant(v, root)))
                        for v in accessions
                    )
                    result.append(count >= 1 and (term["is_repeatable"] or count == 1))
                else:
                    logic = rule["cv_terms_combination_logic"]
                    satisfied = {"AND": all(result), "OR": any(result), "XOR": sum(result) == 1}[logic]
                    if rule_id == "contact_must":
                        rep.warn("contact_mapping_conflict", "mzpeak_index.json",
                                 f"{path}: dedicated-field and contact parameter requirements conflict; "
                                 f"literal contact_must satisfied={satisfied}")
                    elif not satisfied:
                        code = "software_name_cardinality" if rule_id == "software_must" else "file_cv_rule"
                        rep.error(code, "mzpeak_index.json", f"{path}: {rule_id} fails for {accessions}")


def _mapping_values(record, parts, path=""):
    """Resolve the draft mapping syntax, including components[component_type=analyzer]."""
    if not parts:
        yield record, path
        return
    field, bracket, selector = parts[0].partition("[")
    if not isinstance(record, dict) or field not in record or record[field] is None:
        return
    value = record[field]
    if not bracket:
        yield from _mapping_values(value, parts[1:], f"{path}/{field}")
        return
    if not isinstance(value, list):
        return  # JSON Schema reports this type error.
    key, _, wanted = selector.removesuffix("]").partition("=")
    for i, item in enumerate(value):
        if not key or (isinstance(item, dict) and item.get(key) == wanted):
            yield from _mapping_values(item, parts[1:], f"{path}/{field}[{i}]")


class Report:
    def __init__(self, archive):
        self.archive = str(archive)
        self.errors, self.warnings = [], []
        self.counts = Counter()
        self._seen = Counter()

    def _add(self, bucket, level, code, member, msg):
        self.counts[f"{level}:{code}"] += 1
        self._seen[(level, code)] += 1
        if self._seen[(level, code)] <= MAX_MSGS:
            bucket.append({"code": code, "member": member, "message": msg})

    def error(self, code, member, msg):
        self._add(self.errors, "error", code, member, msg)

    def warn(self, code, member, msg):
        self._add(self.warnings, "warning", code, member, msg)

    def as_dict(self):
        n_err = sum(v for k, v in self.counts.items() if k.startswith("error:"))
        n_warn = sum(v for k, v in self.counts.items() if k.startswith("warning:"))
        return {"archive": self.archive, "ok": n_err == 0, "n_errors": n_err,
                "n_warnings": n_warn, "errors": self.errors,
                "warnings": self.warnings, "counts": dict(sorted(self.counts.items()))}


# ---------------------------------------------------------------- spec / schema

class Spec:
    def __init__(self, spec_dir):
        sdir = Path(spec_dir) / "schema"
        if not sdir.is_dir():
            raise SystemExit(f"no schema/ directory under {spec_dir}")
        self.schemas = {p.stem: json.loads(p.read_text("utf-8")) for p in sorted(sdir.glob("*.json"))}
        reg = Registry()  # no `retrieve`: unknown URIs are Unresolvable, never fetched
        for name, s in self.schemas.items():
            res = Resource.from_contents(s, default_specification=_draft7())
            reg = reg.with_resource(REMOTE + name + ".json", res)
            reg = reg.with_resource((sdir / (name + ".json")).resolve().as_uri(), res)
            if "$id" in s:
                reg = reg.with_resource(s["$id"], res)
        self.registry = reg
        self.ref_errors = self._check_refs()
        self.validators = {n: Draft7Validator(self.schemas[n], registry=reg)
                           for n in ("mzpeak_index", "array_index")}

    def uri(self, name):
        return REMOTE + name + ".json"

    def _check_refs(self):
        errs, total = [], 0
        for name, s in self.schemas.items():
            resolver = self.registry.resolver(self.uri(name))
            for ref in _iter_refs(s):
                total += 1
                try:
                    resolver.lookup(ref)
                except Unresolvable as e:
                    errs.append(f"{name}.json: unresolved $ref {ref!r} ({type(e).__name__})")
        self.n_refs = total
        return errs

    def validate(self, name, inst):
        return sorted(self.validators[name].iter_errors(inst), key=lambda e: list(e.absolute_path))

    def key_walk(self, inst):
        """Collect x-key-space values and x-references uses, guided by the schema."""
        spaces, refs = defaultdict(list), []
        self._walk(self.schemas["mzpeak_index"], inst, "", self.registry.resolver(self.uri("mzpeak_index")),
                   spaces, refs, 0)
        return spaces, refs

    def _walk(self, schema, inst, path, resolver, spaces, refs, depth):
        if not isinstance(schema, dict) or depth > 64:
            return
        if "$ref" in schema:
            try:
                r = resolver.lookup(schema["$ref"])
            except Unresolvable:
                return  # reported by _check_refs
            self._walk(r.contents, inst, path, r.resolver, spaces, refs, depth + 1)
        if "x-key-space" in schema and inst is not None:
            spaces[schema["x-key-space"]].append((path, inst))
        if "x-references" in schema and inst is not None:
            if isinstance(inst, list):
                refs.extend((schema["x-references"], f"{path}/{i}", value)
                            for i, value in enumerate(inst) if value is not None)
            else:
                refs.append((schema["x-references"], path, inst))
        if isinstance(inst, dict):
            for k, sub in schema.get("properties", {}).items():
                if k in inst:
                    self._walk(sub, inst[k], f"{path}/{k}", resolver, spaces, refs, depth + 1)
        elif isinstance(inst, list) and isinstance(schema.get("items"), dict):
            for i, v in enumerate(inst):
                self._walk(schema["items"], v, f"{path}/{i}", resolver, spaces, refs, depth + 1)


def _draft7():
    from referencing.jsonschema import DRAFT7
    return DRAFT7


def _iter_refs(node):
    if isinstance(node, dict):
        for k, v in node.items():
            if k == "$ref" and isinstance(v, str):
                yield v
            else:
                yield from _iter_refs(v)
    elif isinstance(node, list):
        for v in node:
            yield from _iter_refs(v)


# ---------------------------------------------------------------- containers

class ZipArchive:
    """Packed archive; members are zero-copy slices of one mmap."""

    def __init__(self, path, rep):
        self.buf = None
        self.fh = open(path, "rb")
        self.mm = mmap.mmap(self.fh.fileno(), 0, access=mmap.ACCESS_READ) if os.path.getsize(path) else b""
        self.buf = pa.py_buffer(self.mm)
        self.members = {}
        try:
            zf = zipfile.ZipFile(self.fh)
        except Exception:
            self.close()
            raise
        seen = Counter()
        for info in zf.infolist():
            if info.is_dir():
                continue
            name = info.filename
            seen[name] += 1
            rep.counts["zip_members"] += 1
            if info.compress_type != zipfile.ZIP_STORED:
                rep.error("zip_not_stored", name, f"compression method {info.compress_type} (container.md: MUST be uncompressed)")
            if info.flag_bits & 0x1:
                rep.error("zip_encrypted", name, "ZIP encryption MUST NOT be used (container.md)")
            if not name.isascii() and not info.flag_bits & 0x800:
                rep.error("zip_name_not_utf8", name, "non-ASCII name without UTF-8 flag (container.md)")
            start = self._data_offset(info, rep)
            if start is not None:
                self.members[name] = (start, info.file_size)  # last instance wins
        for name, n in seen.items():
            if n > 1:
                rep.warn("zip_duplicate_name", name, f"{n} entries; using the last (conformance.md SHOULD)")

    def _data_offset(self, info, rep):
        off = info.header_offset
        hdr = bytes(self.mm[off:off + 30])
        if len(hdr) < 30 or hdr[:4] != b"PK\x03\x04":
            rep.error("zip_bad_local_header", info.filename, f"no local header at {off}")
            return None
        n, m = struct.unpack("<HH", hdr[26:30])
        start = off + 30 + n + m
        if start + info.file_size > len(self.mm):
            rep.error("zip_truncated", info.filename, "member extends past end of file")
            return None
        return start

    def names(self):
        return list(self.members)

    def get(self, name):
        start, size = self.members[name]
        return self.buf.slice(start, size)

    def close(self):
        self.buf = None
        if isinstance(self.mm, mmap.mmap):
            try:
                self.mm.close()
            except BufferError:  # a pyarrow buffer still exports it; GC will release
                pass
        self.fh.close()


class DirArchive:
    def __init__(self, path, rep):
        self.root = Path(path)
        self._maps = []
        self.members = sorted(p.relative_to(self.root).as_posix() for p in self.root.rglob("*") if p.is_file())
        rep.counts["dir_members"] = len(self.members)

    def names(self):
        return list(self.members)

    def get(self, name):
        p = self.root / name
        if p.stat().st_size == 0:
            return pa.py_buffer(b"")
        fh = open(p, "rb")
        mm = mmap.mmap(fh.fileno(), 0, access=mmap.ACCESS_READ)
        self._maps.append((fh, mm))
        return pa.py_buffer(mm)

    def close(self):
        for fh, mm in self._maps:
            try:
                mm.close()
            except BufferError:
                pass
            fh.close()


def sha512(buf):
    h = hashlib.sha512()
    mv = memoryview(buf)
    for i in range(0, len(mv), 1 << 24):
        h.update(mv[i:i + (1 << 24)])
    return h.hexdigest()


# ---------------------------------------------------------------- checks

def check_archive(path, spec, ontology=None):
    rep = Report(path)
    try:
        arc = DirArchive(path, rep) if os.path.isdir(path) else ZipArchive(path, rep)
    except (OSError, zipfile.BadZipFile, ValueError) as e:
        rep.error("archive_unreadable", None, str(e))
        return rep.as_dict()
    try:
        _check(arc, spec, rep, ontology)
    except Exception as e:  # noqa: BLE001 - a gate must report, not crash, on hostile input
        rep.error("checker_exception", None, f"{type(e).__name__}: {e}")
    finally:
        arc.close()
    return rep.as_dict()


def _check(arc, spec, rep, ontology):
    names = set(arc.names())
    if "mzpeak_index.json" not in names:
        rep.error("index_missing", None, "mzpeak_index.json not at archive root (conformance.md)")
        return
    try:
        idx = json.loads(arc.get("mzpeak_index.json").to_pybytes().decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as e:
        rep.error("index_unparsable", "mzpeak_index.json", f"not UTF-8 JSON: {e}")
        return
    for e in spec.validate("mzpeak_index", idx):
        rep.error("index_schema", "mzpeak_index.json", f"/{'/'.join(map(str, e.absolute_path))}: {e.message}")
    if not isinstance(idx, dict):
        return
    files = [f for f in idx.get("files", []) if isinstance(f, dict) and isinstance(f.get("name"), str)]
    meta = idx.get("metadata") if isinstance(idx.get("metadata"), dict) else {}
    if ontology is not None:
        ontology.check_file_rules(idx, spec.schemas["semantic_rules"]["cv_mapping_rule_list"], rep)

    spaces = check_keys(idx, spec, rep)
    cv_ids = {str(v) for _, v in spaces.get("cv", [])}
    prefixes = Counter()
    _collect_curies(idx, prefixes)

    listed = set()
    for f in files:
        name = f["name"]
        listed.add(name)
        if name.startswith("/") or "\\" in name or ".." in name.split("/") or re.match(r"^[A-Za-z]:", name):
            rep.error("member_path", name, "name must be relative to the archive root")
            continue
        if name not in names:
            rep.error("member_missing", name, "listed in files[] but absent")
            continue
        buf = arc.get(name)
        rep.counts["members_hashed"] += 1
        rep.counts["bytes_hashed"] += len(buf)
        if f.get("checksum") != sha512(buf):
            rep.error("checksum_mismatch", name, "SHA-512 differs from files[].checksum (conformance.md)")
    for name in sorted(names - listed - {"mzpeak_index.json"}):
        rep.warn("member_unlisted", name, "not listed in files[]")

    for f in files:
        for cm in f.get("column_mapping") or []:
            if isinstance(cm, dict) and cm.get("path") in ("time", "scan_start_time") and cm.get("unit") not in (None, "UO:0000031"):
                rep.error("time_unit", f["name"], f"{cm['path']} unit {cm.get('unit')} (conformance.md: minutes)")

    if (meta.get("imaging") or {}).get("is_imaging") is True and "IMS" not in cv_ids:
        rep.error("imaging_cv", "mzpeak_index.json", "imaging archive MUST declare IMS in cv_list (profiles/imaging.md)")

    # metadata tables first: their index ranges are the FK targets
    ranges = {}
    order = sorted((f for f in files if f["name"] in names and f.get("data_kind") in PARQUET_KINDS),
                   key=lambda f: f.get("data_kind") != "metadata")
    ctx = {"spec": spec, "ranges": ranges, "spaces": spaces, "counts": {}, "ontology": ontology}
    for f in order:
        pf = open_parquet(arc, f, rep)
        if pf is None:
            continue
        check_page_index(pf, f["name"], rep)
        check_column_mapping_paths(pf, f, rep)
        kind = f["data_kind"]
        if kind in SIGNAL_KINDS:
            check_signal(pf, f, ctx, prefixes, rep)
        elif kind in ("metadata", "scans", "precursors", "selected_ions", "products"):
            check_metadata(pf, f, ctx, rep)
    check_point_counts(ctx, files, arc, names, rep)

    for p, n in sorted(prefixes.items()):
        if p not in cv_ids:
            rep.error("cv_undeclared", "mzpeak_index.json", f"CURIE prefix {p!r} used {n}x but not in metadata.cv_list (conformance.md)")
    for cv in idx.get("metadata", {}).get("cv_list", []):
        if not isinstance(cv, dict) or cv.get("id") not in prefixes:
            continue
        version = str(cv.get("version") or "").strip().lower()
        uri = str(cv.get("uri") or "").strip()
        if (version in {"", "unknown", "unspecified", "latest", "current", "n/a", "none"}
                or not uri or set(uri.split("/")) & {"master", "main", "latest", "HEAD"}):
            rep.error("cv_release", "mzpeak_index.json",
                      f"the writer must identify a fixed release of {cv['id']}: {uri!r}, {version!r}")
    rep.counts["cv_prefixes_used"] = len(prefixes)


def check_keys(idx, spec, rep):
    spaces, refs = spec.key_walk(idx)
    for space, items in spaces.items():
        # uniqueness is per list (index-file.md); group by parent list path
        by_list = defaultdict(Counter)
        for path, v in items:
            by_list[path.rsplit("/", 2)[0]][str(v)] += 1
        for lst, c in by_list.items():
            for v, n in c.items():
                if n > 1:
                    rep.error("id_duplicate", "mzpeak_index.json", f"{space} id {v!r} appears {n}x in {lst or '/'}")
        rep.counts[f"ids:{space}"] = len(items)
    known = {s: {str(v) for _, v in items} for s, items in spaces.items()}
    for space, path, v in refs:
        rep.counts["fk_checked:index"] += 1
        if str(v) not in known.get(space, set()):
            rep.error("fk_unresolved", "mzpeak_index.json", f"{path} = {v!r} not a {space} id")
    return spaces


def _collect_curies(node, out, key=None):
    if isinstance(node, dict):
        for k, v in node.items():
            _collect_curies(v, out, k)
    elif isinstance(node, list):
        for v in node:
            _collect_curies(v, out, key)
    elif isinstance(node, str) and key in CURIE_KEYS:
        m = CURIE.match(node)
        if m and not node.lower().startswith(("http:", "https:", "urn:", "file:")):
            out[m.group(1)] += 1


def open_parquet(arc, f, rep):
    name = f["name"]
    buf = arc.get(name)
    if len(buf) < 12 or buf.slice(0, 4).to_pybytes() != b"PAR1" or buf.slice(len(buf) - 4, 4).to_pybytes() != b"PAR1":
        rep.error("parquet_invalid", name, f"data_kind {f['data_kind']} requires a Parquet file")
        return None
    try:
        pf = pq.ParquetFile(pa.BufferReader(buf))
    except Exception as e:  # noqa: BLE001 - pyarrow raises several types
        rep.error("parquet_invalid", name, str(e))
        return None
    rep.counts["parquet_files"] += 1
    rep.counts["parquet_rows"] += pf.metadata.num_rows
    return pf


def check_page_index(pf, name, rep):
    md = pf.metadata
    for i in range(md.num_row_groups):
        rg = md.row_group(i)
        rep.counts["row_groups"] += 1
        if rg.num_rows == 0:
            rep.counts["row_groups_empty"] += 1
            continue
        for j in range(rg.num_columns):
            c = rg.column(j)
            rep.counts["column_chunks_checked"] += 1
            where = f"row group {i} column {c.path_in_schema}"
            if not c.has_column_index:
                rep.error("no_column_index", name, where)
            if not c.has_offset_index:
                rep.error("no_offset_index", name, where)
            if not c.is_stats_set:
                rep.error("no_statistics", name, where)


def _leaf_paths(schema):
    """Dotted paths of an Arrow schema, skipping list/item levels (index-file.md)."""
    out = set()

    def rec(t, prefix):
        while pa.types.is_list(t) or pa.types.is_large_list(t) or pa.types.is_fixed_size_list(t):
            t = t.value_type
        if pa.types.is_struct(t):
            for k in range(t.num_fields):
                fld = t.field(k)
                p = f"{prefix}.{fld.name}" if prefix else fld.name
                out.add(p)
                rec(fld.type, p)
    for fld in schema:
        out.add(fld.name)
        rec(fld.type, fld.name)
    return out


def check_column_mapping_paths(pf, f, rep):
    paths = None
    for cm in f.get("column_mapping") or []:
        if isinstance(cm, dict) and isinstance(cm.get("path"), str):
            paths = paths or _leaf_paths(pf.schema_arrow)
            rep.counts["column_mappings"] += 1
            if cm["path"] not in paths:
                rep.warn("column_mapping_dangling", f["name"], f"path {cm['path']!r} not in schema")


def _scan(pf, columns):
    """Bounded batches of the given (possibly nested, dotted) columns."""
    for b in pf.iter_batches(batch_size=BATCH, columns=columns):
        yield b


def _field(batch, path):
    parts = path.split(".")
    arr = batch.column(batch.schema.get_field_index(parts[0]))
    for p in parts[1:]:
        if isinstance(arr, pa.ChunkedArray):
            arr = arr.combine_chunks()
        arr = arr.field(p)
    return arr


def _is_uint(t):
    return pa.types.is_unsigned_integer(t)


def check_metadata(pf, f, ctx, rep):
    name, kind, ent = f["name"], f["data_kind"], f.get("entity_type")
    cols = pf.schema_arrow.names
    first = "index" if kind == "metadata" else "source_index"
    if not cols or cols[0] != first:
        rep.error("metadata_first_column", name, f"first column must be {first!r}, got {cols[:1]} (metadata-tables.md)")
        return
    if not pa.types.is_integer(pf.schema_arrow.field(first).type):
        rep.error("metadata_key_type", name, f"{first} must be integer")
        return
    want = [first]
    fks = {}
    if ent == "spectrum" and kind in ("precursors", "selected_ions") and "precursor_index" in cols:
        fks["precursor_index"] = ("range", "spectrum")
    if "data_processing_id" in cols:
        fks["data_processing_id"] = ("space", "data_processing_method")
    if "instrument_configuration_id" in cols:
        fks["instrument_configuration_id"] = ("space", "instrument_configuration")
    want += list(fks)
    ranges, spaces = ctx["ranges"], ctx["spaces"]
    known = {k: {str(v) for _, v in spaces.get(k, [])} for k in ("data_processing_method", "instrument_configuration")}
    expect, n = None, 0
    target = ranges.get(ent)
    for b in _scan(pf, want):
        key = b.column(0)
        if key.null_count:
            rep.error("metadata_key_null", name, f"{first} has nulls")
        v = key.to_numpy(zero_copy_only=False)
        n += len(v)
        if kind == "metadata" and len(v):
            if expect is None:
                expect = int(v[0])
                if ent == "spectrum" and expect != 0:
                    rep.error("metadata_index_start", name, f"spectrum index starts at {expect}, not 0 (spectra.md)")
            seq = np.arange(expect, expect + len(v), dtype=np.int64)
            if not np.array_equal(v.astype(np.int64, copy=False), seq):
                bad = int(np.argmax(v.astype(np.int64) != seq))
                rep.error("metadata_index_sequence", name, f"row {n - len(v) + bad}: index {v[bad]} != {seq[bad]} (+1 per entry)")
                expect = int(v[-1]) + 1
            else:
                expect += len(v)
        elif kind != "metadata" and target is not None and len(v):
            vv = v.astype(np.int64, copy=False)
            out = (vv < target[0]) | (vv > target[1])
            rep.counts["fk_checked:source_index"] += len(vv)
            if out.any():
                rep.error("fk_source_index", name, f"{int(out.sum())} source_index values outside {ent} index {target}")
        for col, (how, tgt) in fks.items():
            a = b.column(b.schema.get_field_index(col))
            if how == "range":
                r = ranges.get(tgt)
                if r is None:
                    continue
                vals = a.drop_null().to_numpy(zero_copy_only=False).astype(np.int64)
                rep.counts[f"fk_checked:{col}"] += len(vals)
                bad = (vals < r[0]) | (vals > r[1])
                if bad.any():
                    rep.error(f"fk_{col}", name, f"{int(bad.sum())} values outside {tgt} index {r}")
            else:
                vals = {str(x) for x in a.drop_null().unique().to_pylist()}
                rep.counts[f"fk_checked:{col}"] += len(vals)
                missing = vals - known[tgt]
                if missing:
                    rep.error(f"fk_{col}", name, f"unknown {tgt} ids {sorted(missing)[:5]}")
    if kind == "metadata":
        if ent in ranges:
            rep.warn("metadata_duplicate", name, f"second metadata table for {ent}")
        ranges[ent] = (expect - n, expect - 1) if n else (0, -1)
        rep.counts[f"entities:{ent}"] = n
    elif target is None:
        rep.warn("fk_no_target", name, f"no metadata table for entity {ent!r}; source_index not resolved")


def check_signal(pf, f, ctx, prefixes, rep):
    name, kind, ent = f["name"], f["data_kind"], f.get("entity_type")
    key = f"{ent}_array_index".encode()
    kv = pf.metadata.metadata or {}
    if key not in kv:
        rep.error("array_index_missing", name, f"no {key.decode()} key-value metadata (signal-data.md)")
        return
    try:
        ai = json.loads(kv[key].decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as e:
        rep.error("array_index_unparsable", name, str(e))
        return
    errs = ctx["spec"].validate("array_index", ai)
    for e in errs:
        rep.error("array_index_schema", name, f"/{'/'.join(map(str, e.absolute_path))}: {e.message}")
    if errs:
        return
    _collect_curies(ai, prefixes)
    prefix, entries = ai["prefix"], ai["entries"]
    rep.counts["array_index_entries"] += len(entries)
    if prefix not in ("point", "chunk"):
        rep.error("array_index_prefix", name, f"prefix {prefix!r} is neither 'point' nor 'chunk' (conformance.md)")
        return
    schema = pf.schema_arrow
    if prefix not in schema.names or not pa.types.is_struct(schema.field(prefix).type):
        rep.error("layout_root", name, f"no struct column {prefix!r}")
        return
    root = schema.field(prefix).type
    children = [root.field(i).name for i in range(root.num_fields)]
    paths = _leaf_paths(schema)
    shape_bad = False
    for e in entries:
        if ctx["ontology"] is not None:
            ctx["ontology"].check_entry(e, name, rep)
        if not e["path"].startswith(prefix + "."):
            rep.error("array_path_prefix", name, f"{e['path']} not under {prefix}")
            shape_bad = True
        elif e["path"] not in paths:
            rep.error("array_path_missing", name, f"{e['path']} not in Parquet schema")
            shape_bad = True
        if e.get("context") != ent:
            rep.warn("array_context", name, f"{e['path']} context {e.get('context')!r} != entity_type {ent!r}")

    idx_path = f"{prefix}.{ent}_index"
    idx_entries = [e for e in entries if e["path"] == idx_path]
    # The role and PSI-MS type are defined on the descriptor (signal-data.md,
    # Indexing). Excluding it from the layout-family check does not assign its role.
    if not idx_entries:
        rep.error("entity_index_entry_absent", name, f"no array-index entry for {idx_path}")
    elif len(idx_entries) > 1:
        rep.error("entity_index_entry", name, f"{len(idx_entries)} entries for {idx_path}")
    for ie in idx_entries[:1]:
        if ie["buffer_format"] != "index" or ie["array_type"] != "MS:1003870" or ie["data_type"] != "MS:1000522":
            rep.error("entity_index_entry", name, "index entry needs buffer_format index, MS:1003870, MS:1000522 (signal-data.md)")
    if not children or children[0] != f"{ent}_index":
        rep.error("entity_index_first", name, f"first column under {prefix} is {children[:1]} (layouts: MUST be {ent}_index)")
        return
    t_idx = root.field(f"{ent}_index").type
    if not (_is_uint(t_idx) and t_idx.bit_width == 64):
        rep.error("entity_index_type", name, f"{idx_path} is {t_idx}, must be unsigned 64-bit (signal-data.md)")
    for e in entries:
        if e["path"] == idx_path or e["buffer_format"] != "index":
            continue
        if e["array_type"] == "MS:1000595":  # parallel time index
            leaf = e["path"].split(".", 1)[1]
            t = root.field(leaf).type if leaf in children else None
            if e.get("unit") != "UO:0000031":
                rep.error("time_unit", name, f"{e['path']} unit {e.get('unit')} must be UO:0000031")
            if t is not None and not pa.types.is_float64(t):
                rep.error("time_index_type", name, f"{e['path']} is {t}, must be float64")

    others = [e for e in entries if e["buffer_format"] != "index"]
    if prefix == "point":
        bad = [e["path"] for e in others if e["buffer_format"] != "point"]
        if bad:
            rep.error("layout_mixed", name, f"point layout with non-point entries {bad}")
            shape_bad = True
    else:
        bad = [e["path"] for e in others if not e["buffer_format"].startswith("chunk_")]
        if bad:
            rep.error("layout_mixed", name, f"chunk layout with non-chunk entries {bad}")
            shape_bad = True
        for bf in ("chunk_start", "chunk_end", "chunk_encoding", "chunk_values"):
            c = sum(e["buffer_format"] == bf for e in others)
            if c != 1:
                rep.error("chunk_columns", name, f"{bf} appears {c}x, MUST be exactly once (signal-data.md)")
                shape_bad = True
    if shape_bad:
        return  # don't scan data whose declared shape is already wrong

    # The entity index is always the outermost key. Ranked non-index arrays are then
    # compared lexicographically in rank order; writers differ on whether the main axis
    # is rank 0 or 1 (signal-data.md text vs. examples), and the order is what matters.
    ranks = sorted((e for e in others if isinstance(e.get("sorting_rank"), int)),
                   key=lambda e: e["sorting_rank"])
    by_bf = {e["buffer_format"]: e for e in others}
    count_col = None  # point layout: one row per point
    if prefix == "chunk":
        sec = [e for e in others if e["buffer_format"] == "chunk_secondary" and not e.get("transform")]
        for e in sec:
            leaf = e["path"].split(".", 1)[1]
            t = root.field(leaf).type if leaf in children else None
            if t is not None and (pa.types.is_list(t) or pa.types.is_large_list(t)):
                count_col = e["path"]
                break
    scan_signal(pf, name, ent, kind, prefix, idx_path, ranks, by_bf, count_col, ctx, rep)


def _lex_violations(cols, same):
    """Count consecutive-row pairs (i-1,i) with same entity whose rank tuple decreases."""
    if len(cols[0]) < 2:
        return 0
    decided = np.zeros(len(cols[0]) - 1, dtype=bool)
    bad = np.zeros_like(decided)
    for c in cols:
        lt = c[1:] < c[:-1]
        gt = c[1:] > c[:-1]
        bad |= ~decided & lt
        decided |= lt | gt
    return int((bad & same).sum())


def scan_signal(pf, name, ent, kind, prefix, idx_path, ranks, by_bf, count_col, ctx, rep):
    target = ctx["ranges"].get(ent)
    cols = [idx_path]
    rank_paths = [e["path"] for e in ranks] if prefix == "point" else []
    cols += rank_paths
    cs = by_bf.get("chunk_start", {}).get("path") if prefix == "chunk" else None
    ce = by_bf.get("chunk_end", {}).get("path") if prefix == "chunk" else None
    cols += [c for c in (cs, ce, count_col) if c]
    cols = list(dict.fromkeys(cols))
    prev_idx = None
    carry = None  # last non-null rank tuple row (idx, values...)
    prev_chunk = None  # (idx, start, end)
    counts = Counter()  # entity index -> points written
    n_rank_bad = n_chunk_bad = n_order_bad = n_fk_bad = 0
    for b in _scan(pf, cols):
        idx = _field(b, idx_path)
        if idx.null_count:
            rep.error("entity_index_null", name, f"{idx_path} has nulls")
            idx = idx.fill_null(0)
        iv = idx.to_numpy(zero_copy_only=False).astype(np.uint64)
        if len(iv) == 0:
            continue
        rep.counts["signal_rows_scanned"] += len(iv)
        seq = iv if prev_idx is None else np.concatenate([[prev_idx], iv])
        n_order_bad += int((seq[1:] < seq[:-1]).sum())
        prev_idx = iv[-1]
        if target is not None:
            i64 = iv.astype(np.int64)
            n_fk_bad += int(((i64 < target[0]) | (i64 > target[1])).sum())
        if prefix == "point":
            u, c = np.unique(iv, return_counts=True)
            counts.update(dict(zip(u.tolist(), c.tolist())))
            if rank_paths:
                arrs = [_field(b, p) for p in rank_paths]
                valid = np.ones(len(iv), dtype=bool)
                for a in arrs:
                    if a.null_count:
                        valid &= ~a.is_null().to_numpy(zero_copy_only=False)
                vals = [a.fill_null(0).to_numpy(zero_copy_only=False)[valid] if a.null_count else
                        a.to_numpy(zero_copy_only=False)[valid] for a in arrs]
                ii = iv[valid]
                if carry is not None:
                    ii = np.concatenate([[carry[0]], ii])
                    vals = [np.concatenate([[cv], v]) for cv, v in zip(carry[1:], vals)]
                if len(ii):
                    n_rank_bad += _lex_violations(vals, ii[1:] == ii[:-1])
                    carry = (ii[-1], *[v[-1] for v in vals])
        else:
            if count_col:
                lens = pc.list_value_length(_field(b, count_col)).fill_null(0).to_numpy(zero_copy_only=False)
                u, inv = np.unique(iv, return_inverse=True)
                counts.update(dict(zip(u.tolist(), np.bincount(inv, weights=lens).astype(np.int64).tolist())))
            if cs and ce:
                s = _field(b, cs)
                e = _field(b, ce)
                valid = ~(s.is_null().to_numpy(zero_copy_only=False) | e.is_null().to_numpy(zero_copy_only=False))
                sv = s.fill_null(0).to_numpy(zero_copy_only=False)[valid].astype(np.float64)
                ev = e.fill_null(0).to_numpy(zero_copy_only=False)[valid].astype(np.float64)
                ii = iv[valid]
                n_chunk_bad += int((sv > ev).sum())
                if prev_chunk is not None:
                    ii = np.concatenate([[prev_chunk[0]], ii])
                    sv = np.concatenate([[prev_chunk[1]], sv])
                    ev = np.concatenate([[prev_chunk[2]], ev])
                if len(ii):
                    same = ii[1:] == ii[:-1]
                    n_chunk_bad += int((same & ((sv[1:] < sv[:-1]) | (sv[1:] < ev[:-1]))).sum())
                    prev_chunk = (ii[-1], sv[-1], ev[-1])
    if n_order_bad:
        rep.error("entity_index_order", name, f"{n_order_bad} descending steps in {idx_path} (rank 0 ascending, rows contiguous)")
    if n_fk_bad:
        rep.error("fk_entity_index", name, f"{n_fk_bad} rows reference {ent} indices outside metadata range {target}")
    elif target is None:
        rep.warn("fk_no_target", name, f"no metadata table for entity {ent!r}")
    if n_rank_bad:
        rep.error("sorting_rank_order", name, f"{n_rank_bad} row pairs violate ascending sorting ranks {rank_paths}")
    if n_chunk_bad:
        rep.error("chunk_order", name, f"{n_chunk_bad} chunks overlapping, descending, or start > end")
    rep.counts["sorting_rank_columns_checked"] += len(rank_paths)
    if prefix == "point" or count_col:
        ctx["counts"][(ent, kind)] = counts


def check_point_counts(ctx, files, arc, names, rep):
    col_for = {"data_arrays": "number_of_data_points", "peaks": "number_of_peaks"}
    meta = {f.get("entity_type"): f for f in files
            if f.get("data_kind") == "metadata" and f["name"] in names}
    for (ent, kind), counts in ctx["counts"].items():
        mf = meta.get(ent)
        col = col_for[kind]
        if mf is None:
            continue
        pf = pq.ParquetFile(pa.BufferReader(arc.get(mf["name"])))
        if col not in pf.schema_arrow.names:
            if ent == "spectrum" and counts:
                rep.error("count_column_missing", mf["name"], f"{col} absent but {kind} has data (spectra.md)")
            continue
        bad = checked = 0
        first_bad = None
        for b in _scan(pf, ["index", col]):
            for i, v in zip(b.column(0).to_pylist(), b.column(1).to_pylist()):
                have = counts.get(i, 0)
                checked += 1
                # null = not recorded: only an error when points exist for a spectrum (spectra.md MUST)
                if (v is None and have and ent == "spectrum") or (v is not None and v != have):
                    bad += 1
                    first_bad = first_bad or (i, v, have)
        rep.counts[f"counts_checked:{ent}:{kind}"] = checked
        if bad:
            i, v, have = first_bad
            rep.error("count_mismatch", mf["name"], f"{bad} {ent} rows: {col} != points in {kind} (first: index {i}: {v} vs {have})")


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--spec", required=True, help="pinned mzPeak specification checkout")
    ap.add_argument("--json", help="write the machine-readable report here")
    ap.add_argument("--obo", action="append", default=[], metavar="PATH",
                    help="local ontology snapshot for signal CURIE validation (repeatable)")
    ap.add_argument("archives", nargs="+", metavar="ARCHIVE")
    a = ap.parse_args(argv)
    spec = Spec(a.spec)
    try:
        ontology = SignalOntology(a.obo) if a.obo else None
    except (OSError, UnicodeError) as e:
        ap.error(f"cannot load ontology: {e}")
    out = {"spec": str(Path(a.spec).resolve()), "spec_refs_checked": spec.n_refs,
           "spec_ref_errors": spec.ref_errors, "archives": []}
    if a.obo:
        out["obo"] = [str(Path(path).resolve()) for path in a.obo]
    # a spec whose $refs don't resolve can't validate anything: report and stop
    for p in ([] if spec.ref_errors else a.archives):
        out["archives"].append(check_archive(p, spec, ontology))
    out["ok"] = not spec.ref_errors and all(r["ok"] for r in out["archives"])
    for r in out["archives"]:
        print(f"{'PASS' if r['ok'] else 'FAIL'} {r['archive']}  errors={r['n_errors']} warnings={r['n_warnings']}")
        for e in r["errors"]:
            print(f"  E {e['code']} [{e['member']}] {e['message']}")
    for e in spec.ref_errors:
        print(f"  SPEC {e}")
    if a.json:
        Path(a.json).write_text(json.dumps(out, indent=2, default=str))
    if spec.ref_errors:
        return 2
    return 0 if out["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
