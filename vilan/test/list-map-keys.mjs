function __at(list, index, location) {
	if (index >= 0 && index < list.length) return list[index];
	throw __panic("index out of bounds: the length is " + list.length + " but the index is " + index, location);
}
function __clone(value) {
	if (Array.isArray(value)) return value.map(__clone);
	if (value instanceof Set) return new Set([ ...value ].map(__clone));
	if (value instanceof Map) return new Map([ ...value ].map(([ k, v ]) => [ __clone(k), __clone(v) ]));
	return value;
}
function __dbg(write, location, entries) {
	if (entries.length === 0) {
		write("[" + location + "]");
		return;
	}
	for (const entry of entries) {
		const head = "[" + location + "] " + entry[0] + " = ";
		write(head + __dbg_layout(entry[1], __dbg_width(head), 0));
	}
}
function __dbg_value(write, location, text, show, value) {
	__dbg(write, location, [ [ text, show(value) ] ]);
	return value;
}
function __dbg_values(write, location, texts, shows, values, spread) {
	__dbg(write, location, values.map((value, index) => [ texts[index], shows[index](value) ]));
	return spread ? values.flatMap((value, index) => spread[index] ? value : [ value ]) : values;
}
function __dbg_group(open, close, padded, entries, fill) {
	return { o: open, c: close, p: padded, e: entries, f: fill === true };
}
function __dbg_list(items, show, fill) {
	const entries = [];
	const shown = Math.min(items.length, 100);
	for (let index = 0; index < shown; index++) entries.push([ "", show(items[index]) ]);
	if (items.length > shown) entries.push([ "", "… " + (items.length - shown) + " more" ]);
	return __dbg_group("[", "]", false, entries, fill);
}
const __dbg_seen = [];
function __dbg_shared(cell, show) {
	if (__dbg_seen.includes(cell)) return "<cycle>";
	__dbg_seen.push(cell);
	try {
		return __dbg_group("Shared(", ")", false, [ [ "", show(cell.v) ] ]);
	} finally {
		__dbg_seen.pop();
	}
}
function __dbg_members(open, items, show, fill) {
	const entries = [];
	for (const item of items) {
		if (entries.length === 100) {
			entries.push([ "", "… " + (items.length - 100) + " more" ]);
			break;
		}
		entries.push(show(item));
	}
	return __dbg_group(open, "}", true, entries, fill);
}
function __dbg_map(open, table, showKey, showValue) {
	const items = [];
	for (const entry of table[0].values()) if (entry[1][0] === 0) items.push([ entry[0], entry[1][1] ]);
	return __dbg_members(open, items, (entry) => [ __dbg_flat(showKey(entry[0])) + " => ", showValue(entry[1]) ]);
}
function __dbg_set(open, table, show, fill) {
	const items = [];
	for (const entry of table[0].values()) if (entry[1][0] === 0) items.push(entry[0]);
	return __dbg_members(open, items, (item) => [ "", show(item) ], fill);
}
function __dbg_str(text) {
	let out = "\"";
	for (const character of text) {
		if (character === "\\") out += "\\\\";
		else if (character === "\"") out += "\\\"";
		else if (character === "\n") out += "\\n";
		else if (character === "\t") out += "\\t";
		else if (character === "\r") out += "\\r";
		else if (character === "\0") out += "\\0";
		else if (character < " " || character === "\x7f") out += "\\u{" + character.charCodeAt(0).toString(16) + "}";
		else out += character;
	}
	return out + "\"";
}
function __dbg_float(value) {
	if (Object.is(value, -0)) return "-0.0";
	const text = String(value);
	return Number.isInteger(value) && !text.includes("e") ? text + ".0" : text;
}
function __dbg_width(text) {
	let width = 0;
	for (const _ of text) width++;
	return width;
}
function __dbg_flat(document) {
	if (typeof document === "string") return document;
	if (document.e.length === 0) return document.o + document.c;
	const inner = document.e.map((entry) => entry[0] + __dbg_flat(entry[1])).join(", ");
	return document.p ? document.o + " " + inner + " " + document.c : document.o + inner + document.c;
}
function __dbg_layout(document, column, indent) {
	const flat = __dbg_flat(document);
	if (typeof document === "string" || document.e.length === 0 || column + __dbg_width(flat) <= 80) return flat;
	const pad = " ".repeat(indent + 2);
	let out = document.o + "\n";
	if (document.f) {
		let line = "";
		for (const entry of document.e) {
			const text = entry[0] + __dbg_flat(entry[1]) + ",";
			if (line === "") line = pad + text;
			else if (__dbg_width(line) + 1 + __dbg_width(text) > 80) {
				out += line + "\n";
				line = pad + text;
			} else line += " " + text;
		}
		return out + line + "\n" + " ".repeat(indent) + document.c;
	}
	for (const entry of document.e) out += pad + entry[0] + __dbg_layout(entry[1], __dbg_width(pad + entry[0]), indent + 2) + ",\n";
	return out + " ".repeat(indent) + document.c;
}
function __hash(value) {
	return (typeof value === "object" && value !== null) ? JSON.stringify(value) : value;
}
function __mkey_get(value, key, copy) {
	const place = __mkey_reach(value, key);
	if (place === null) return [ 1 ];
	const field = place[0][place[1]];
	return [ 0, copy ? __clone(field) : field ];
}
function __mkey_lend(value, key, body, scalar) {
	const place = __mkey_reach(value, key);
	if (place === null) return false;
	body(scalar ? place : place[0][place[1]]);
	return true;
}
function __mkey_reach(value, key) {
	const parts = key[0][0];
	const last = parts.length - 1;
	for (let at = 0; ; at++) {
		const part = parts[at];
		const kind = part[3][0];
		let slot = part[1];
		if (kind === 1) {
			if (value[0] !== slot) return null;
			slot = 1 + part[3][1];
		} else if (kind === 2) {
			if (slot >= value.length) return null;
		} else if (kind === 3) {
			const entry = value[0][0].get(part[3][1]);
			if (entry === undefined || entry[1][0] !== 0) return null;
			value = entry[1];
			slot = 1;
		}
		if (at === last) return [ value, slot ];
		value = value[slot];
	}
}
function __nmap_get(table, hash) {
	const entry = table[0].get(hash);
	return entry !== undefined && entry[1][0] === 0 ? [ 0, __clone(entry[1][1]) ] : [ 1 ];
}
function __nmap_insert(table, hash, key, value) {
	__nmap_settle(table);
	const entry = table[0].get(hash);
	if (entry === undefined) table[0].set(hash, [ key, [ 0, value ] ]);
	else {
		entry[0] = key;
		if (entry[1][0] !== 0 || entry[1][1] !== value) entry[1] = [ 0, value ];
	}
}
function __nmap_len(table) {
	const hash = table[1];
	if (hash !== undefined) {
		const entry = table[0].get(hash);
		if (entry !== undefined && entry[1][0] === 1) return table[0].size - 1;
	}
	return table[0].size;
}
function __nmap_settle(table) {
	const hash = table[1];
	if (hash === undefined) return;
	table[1] = undefined;
	const entry = table[0].get(hash);
	if (entry !== undefined && entry[1][0] === 1) table[0].delete(hash);
}
function __panic(message, location) {
	const error = new Error(message);
	error.name = "panicked at " + location;
	Object.defineProperty(error, "location", { value: location });
	if (Error.captureStackTrace) Error.captureStackTrace(error, __panic);
	return error;
}
function eq(self, b) {
	return self === b;
}
function hash(self) {
	return __hash(self);
}
function assert(condition, message, caller) {
	let $h = null;
	if (!(condition)) {
		$h = (() => {
			throw __panic(message, caller);
		})();
	}
	return $h;
}
function name(self) {
	let name3 = "";
	for (const step of self[0]) {
		name3 = name3 + spelled(step, name3 === "");
	}
	return name3;
}
function starts_with(self, prefix) {
	if (prefix[0].length > self[0].length) {
		return false;
	}
	let at2 = 0;
	for (const step of prefix[0]) {
		if (!(same_place(step, __at(self[0], at2, "std/src/key.vl:154:25")))) {
			return false;
		}
		at2 = at2 + 1;
	}
	return true;
}
function then(self, next) {
	let parts = [  ];
	for (const step of self[0]) {
		parts.push(__clone(step));
	}
	for (const step2 of next[0]) {
		parts.push(__clone(step2));
	}
	return [ parts ];
}
function eq2(self, other) {
	return eq(__hash(self[0]), __hash(other[0]));
}
function written(path) {
	if (path[0].length === 0) {
		return "";
	}
	let out = owner_name(__at(path[0], 0, "std/src/key.vl:261:23"));
	for (const step of path[0]) {
		out = out + spelled(step, false);
	}
	return out;
}
function owner_name(step) {
	const segments = step[0].split("::");
	return __at(__at(segments, segments.length - 1, "std/src/key.vl:272:2").split("#"), 0, "std/src/key.vl:272:2");
}
function spelled(step, leads) {
	const $C = step[3];
	let $D = null;
	if ($C[0] === 0) {
		let $E = null;
		if (leads) {
			$E = step[2];
		} else {
			$E = "." + step[2];
		}
		$D = $E;
	} else if ($C[0] === 1) {
		const position = $C[1];
		const width = $C[2];
		let $F = null;
		if (width > 1) {
			$F = "::" + step[2] + "." + position;
		} else {
			$F = "::" + step[2];
		}
		$D = $F;
	} else if ($C[0] === 2) {
		$D = "[" + step[1] + "]";
	} else {
		const hash2 = $C[1];
		$D = "[" + JSON.stringify(hash2) + "]";
	}
	return $D;
}
function same_place(step, other) {
	if (step[1] !== other[1] || step[0] !== other[0]) {
		return false;
	}
	const $u = step[3];
	let $v = null;
	if ($u[0] === 0) {
		const $w = other[3];
		$v = $w[0] === 0;
	} else if ($u[0] === 1) {
		const position = $u[1];
		const $x = other[3];
		let $y = null;
		if ($x[0] === 1) {
			const other_position = $x[1];
			$y = position === other_position;
		} else {
			$y = false;
		}
		$v = $y;
	} else if ($u[0] === 2) {
		const $z = other[3];
		$v = $z[0] === 2;
	} else {
		const hash2 = $u[1];
		const $A = other[3];
		let $B = null;
		if ($A[0] === 3) {
			const other_hash = $A[1];
			$B = eq(hash2, other_hash);
		} else {
			$B = false;
		}
		$v = $B;
	}
	return $v;
}
function eq3(self, b) {
	const $c = self;
	let $f = null;
	if ($c[0] === 0) {
		const $d = b;
		let $e = null;
		if ($d[0] === 0) {
			$e = $c[1] === $d[1];
		} else {
			$e = false;
		}
		$f = $e;
	} else {
		const $g = b;
		$f = $g[0] === 1;
	}
	return $f;
}
function bump(d2, key) {
	return __mkey_lend(d2, key, (s) => {
		s[0][s[1]] = s[0][s[1]] + 1;
		return;
	}, 1);
}
function new2() {
	const table = [ new Map(), undefined ];
	return [ table ];
}
function insert(self, key, value) {
	__nmap_insert(self[0], hash(key), __clone(key), __clone(value));
}
const $a = [ [ [ [ "list-map-keys.vl::Doc", 0, "tags", [ 0 ] ] ] ] ];
function $b(a0, value) {
	const v1 = value[0];
	if (a0 >= v1.length) {
		return [ 1 ];
	}
	return [ 0, v1[a0] ];
}
const $i = [ [ [ [ "list-map-keys.vl::Doc", 1, "scores", [ 0 ] ] ] ] ];
function $j(a0, value) {
	const v1 = value[1][0][0].get(a0);
	if (v1 === undefined || v1[1][0] !== 0) {
		return [ 1 ];
	}
	return [ 0, v1[1][1] ];
}
const $k = [ [ [ [ "list-map-keys.vl::Doc", 3, "rows", [ 0 ] ] ] ] ];
const $l = [ [ [ [ "list-map-keys.vl::Row", 1, "note", [ 0 ] ] ] ] ];
const $m = [ [ [ [ "std/src/option.vl::Option", 0, "Some", [ 1, 0, 1 ] ] ] ] ];
function $n(a0, value) {
	const v1 = value[3];
	if (a0 >= v1.length) {
		return [ 1 ];
	}
	const v3 = v1[a0][1];
	if (v3[0] !== 0) {
		return [ 1 ];
	}
	return [ 0, v3[1] ];
}
const $o = [ [ [ [ "list-map-keys.vl::Doc", 2, "grid", [ 0 ] ] ] ] ];
function $p(a0, value, field) {
	const v1 = value[2];
	if (a0 >= v1.length) {
		return false;
	}
	v1[a0] = field;
	return true;
}
function $q(a0, value, field) {
	const v1 = value[0];
	if (a0 >= v1.length) {
		return false;
	}
	v1[a0] = field;
	return true;
}
function $r(a0, value, field) {
	const v1 = value[1][0][0].get(a0);
	if (v1 === undefined || v1[1][0] !== 0) {
		return false;
	}
	v1[1][1] = field;
	return true;
}
const $s = [ [ [ [ "list-map-keys.vl::Row", 0, "name", [ 0 ] ] ] ] ];
function $t(a0, value, body) {
	const v1 = value[3];
	if (a0 >= v1.length) {
		return false;
	}
	body([ v1[a0], 0 ]);
	return true;
}
function len(self) {
	return __nmap_len(self[0]);
}
function get(self, key) {
	return __nmap_get(self[0], hash(key));
}
function maybe(self) {
	return [ __clone(self[0]) ];
}
function then2(self, next) {
	return [ then(self[0], next[0]) ];
}
function at(self, at2) {
	return then2(maybe(self), [ [ [ [ "", at2, "", [ 2 ] ] ] ] ]);
}
function nth(key, at2, subject) {
	return __mkey_get(subject, at(key, at2), 0);
}
function eq4(self, other) {
	return eq2(self[0], other[0]);
}
function entry(self, key) {
	return then2(maybe(self), [ [ [ [ "", 0, "", [ 3, hash(key) ] ] ] ] ]);
}
function starts_with2(self, prefix) {
	return starts_with(self[0], prefix[0]);
}
function name2(self) {
	return name(self[0]);
}
function debug(self) {
	return written(self[0]);
}
function __show_i32(value) {
	return "" + value;
}
function __show_Option_i32(value) {
	if (value[0] === 0) {
		return __dbg_group("Some(", ")", false, [ [ "", __show_i32(value[1]) ] ]);
	}
	return "None";
}
function __show_i32_4(value) {
	return __dbg_list(value, __show_i32, true);
}
function __show_str(value) {
	return __dbg_str(value);
}
function __show_Option_str(value) {
	if (value[0] === 0) {
		return __dbg_group("Some(", ")", false, [ [ "", __show_str(value[1]) ] ]);
	}
	return "None";
}
let scores = new2();
insert(scores, "ada", 3);
let d = [ [ "a", "b", "c" ], scores, [ 1, 2, 3, 4 ], [ [ "r0", [ 1 ] ], [ "r1", [ 0, "n" ] ] ] ];
const i = 1;
assert(eq3($b(i, d), [ 0, "b" ]), "a position", "list-map-keys.vl:46:2");
assert(eq3($b(7, d), [ 1 ]), "past the end misses", "list-map-keys.vl:47:2");
assert(eq3($j(hash("ada"), d), [ 0, 3 ]), "an entry", "list-map-keys.vl:48:2");
assert(eq3($j(hash("bo"), d), [ 1 ]), "an absent entry misses", "list-map-keys.vl:49:2");
assert(eq3($n(i, d), [ 0, "n" ]), "a variant step past a value step", "list-map-keys.vl:50:2");
assert($p(3, d, 40), "an array position", "list-map-keys.vl:51:2");
assert(!($q(3, d, "x")), "a put never pushes", "list-map-keys.vl:52:2");
assert(!($r(hash("bo"), d, 1)), "a put never inserts", "list-map-keys.vl:53:2");
assert(bump(d, [ [ [ $i[0][0][0], [ "", 0, "", [ 3, hash("ada") ] ] ] ] ]), "a held key lends its place", "list-map-keys.vl:54:2");
assert($t(0, d, (name3) => {
	name3[0][name3[1]] = name3[0][name3[1]] + "!";
	return;
}), "a change writes in place", "list-map-keys.vl:55:2");
console.log(String(d[0].length));
console.log(String(len(d[1])));
console.log(__dbg_flat(__show_Option_i32(get(d[1], "ada"))));
console.log(__dbg_flat(__show_i32_4(d[2])));
console.log(__at(d[3], 0, "list-map-keys.vl:62:8")[0]);
console.log(__dbg_flat(__show_Option_str(nth($a, 2, d))));
assert(eq4(at($a, i), [ [ [ $a[0][0][0], [ "", 1, "", [ 2 ] ] ] ] ]), "equal positions, however written", "list-map-keys.vl:65:2");
assert(eq4(entry($i, "ada"), [ [ [ $i[0][0][0], [ "", 0, "", [ 3, hash("ada") ] ] ] ] ]), "equal entries", "list-map-keys.vl:66:2");
assert(!(eq4([ [ [ $a[0][0][0], [ "", 1, "", [ 2 ] ] ] ] ], [ [ [ $a[0][0][0], [ "", 2, "", [ 2 ] ] ] ] ])), "two positions are disjoint", "list-map-keys.vl:67:2");
assert(starts_with2([ [ [ $k[0][0][0], [ "", 1, "", [ 2 ] ], $s[0][0][0] ] ] ], [ [ [ $k[0][0][0], [ "", 1, "", [ 2 ] ] ] ] ]), "a path starts with its value step", "list-map-keys.vl:68:2");
console.log(name2([ [ [ $k[0][0][0], [ "", i, "", [ 2 ] ], $s[0][0][0] ] ] ]));
console.log(name2([ [ [ $i[0][0][0], [ "", 0, "", [ 3, hash("ada") ] ] ] ] ]));
console.log(debug([ [ [ $o[0][0][0], [ "", 2, "", [ 2 ] ] ] ] ]));
//# sourceMappingURL=list-map-keys.mjs.map
