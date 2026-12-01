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
function __json_kind(value) {
	if (value === null) return "null";
	if (Array.isArray(value)) return "array";
	return typeof value;
}
function __key_at(value, key) {
	const parts = key[0][0];
	for (let at = 0; at < parts.length; at++) value = value[parts[at][1]];
	return value;
}
function __key_put(value, key, field) {
	const parts = key[0][0];
	const last = parts.length - 1;
	for (let at = 0; at < last; at++) value = value[parts[at][1]];
	return value[parts[last][1]] = field;
}
function __list_pop(list) {
	return list.length === 0 ? [ 1 ] : [ 0, list.pop() ];
}
function __mkey_get(value, key, copy) {
	const place = __mkey_reach(value, key);
	if (place === null) return [ 1 ];
	const field = place[0][place[1]];
	return [ 0, copy ? __clone(field) : field ];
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
function __panic(message, location) {
	const error = new Error(message);
	error.name = "panicked at " + location;
	Object.defineProperty(error, "location", { value: location });
	if (Error.captureStackTrace) Error.captureStackTrace(error, __panic);
	return error;
}
function __substring(text, start, end) {
	if (0 <= start && start <= end && end <= text.length) return text.substring(__code_point_floor(text, start), __code_point_floor(text, end));
	throw "substring out of range: the length is " + text.length + " but the range is " + start + ".." + end + " — substring requires 0 <= start <= end <= len and never clamps or swaps; to drop a known affix use strip_prefix/strip_suffix, and for the rest of the string pass s.len() as the end";
}
function __code_point_floor(text, at) {
	return at > 0 && (text.charCodeAt(at) & 0xFC00) === 0xDC00 && (text.charCodeAt(at - 1) & 0xFC00) === 0xD800 ? at - 1 : at;
}
function __try_parse_json(text) {
	try {
		return [ 0, JSON.parse(text) ];
	} catch (error) {
		return [ 1 ];
	}
}
function eq(self, b) {
	return self === b;
}
function assert(condition, message, caller) {
	let $H = null;
	if (!(condition)) {
		$H = (() => {
			throw __panic(message, caller);
		})();
	}
	return $H;
}
function from_json_value(value2) {
	let $i = null;
	if (__json_kind(value2) === "number") {
		$i = [ 0, Number(value2) ];
	} else {
		$i = [ 1, "expected a number" ];
	}
	return $i;
}
function new2() {
	return [ "", false, [  ], [  ] ];
}
function value(self, text) {
	if (self[1]) {
		self[0] = self[0] + ",";
	}
	self[0] = self[0] + text;
	self[1] = true;
}
function open(self, opener) {
	value(self, opener);
	self[2].push(true);
	self[1] = false;
}
function close(self, closer) {
	self[0] = self[0] + closer;
	const $U = __list_pop(self[2]);
	let $V = null;
	if ($U[0] === 0) {
		const saved = $U[1];
		$V = saved;
	} else {
		$V = false;
	}
	self[1] = $V;
}
function result(self) {
	return self[0];
}
function begin_list(self, length) {
	open(self, "[");
}
function end_list(self) {
	close(self, "]");
}
function str_value(self, value2) {
	value(self, JSON.stringify(value2));
}
function i32_value(self, value2) {
	value(self, "" + value2);
}
function new3(root) {
	let stack = [  ];
	stack.push(__clone(root));
	return [ stack, [ 1 ], [  ] ];
}
function ok(self) {
	const $aa = self[1];
	let $ab = null;
	if ($aa[0] === 0) {
		const _reason = $aa[1];
		$ab = false;
	} else {
		$ab = true;
	}
	return $ab;
}
function report(self, reason) {
	const $Y = self[1];
	let $Z = null;
	if ($Y[0] === 0) {
		const _first = $Y[1];
		$Z = undefined;
	} else {
		self[1] = [ 0, reason ];
		$Z = undefined;
	}
	return $Z;
}
function take(self) {
	if (!(ok(self))) {
		return JSON.parse("null");
	}
	const $ac = __list_pop(self[0]);
	let $ad = null;
	if ($ac[0] === 0) {
		const value2 = $ac[1];
		$ad = value2;
	} else {
		report(self, "unexpected end of document");
		$ad = JSON.parse("null");
	}
	return $ad;
}
function expect(self, value2, wanted, name3) {
	if (!(ok(self))) {
		return false;
	}
	if (__json_kind(value2) === wanted) {
		return true;
	}
	report(self, "expected " + name3 + ", found " + found_kind(value2));
	return false;
}
function expect_integer(self, value2, signed) {
	if (!(expect(self, value2, "number", "a number"))) {
		return false;
	}
	const $ai = integer_lane_failure(value2, signed);
	let $aj = null;
	if ($ai[0] === 0) {
		const reason = $ai[1];
		report(self, reason);
		$aj = false;
	} else {
		$aj = true;
	}
	return $aj;
}
function integer_lane_failure(value2, signed) {
	const number = Number(value2);
	if (number !== Math.floor(number)) {
		return [ 0, "expected a whole number, found " + number ];
	}
	if (!(signed) && number < 0.0) {
		return [ 0, "expected a non-negative number, found " + number ];
	}
	return [ 1 ];
}
function found_kind(value2) {
	const $ae = __json_kind(value2);
	let $af = null;
	if ($ae === "null") {
		$af = "null";
	} else if ($ae === "boolean") {
		$af = "a boolean";
	} else if ($ae === "number") {
		$af = "a number";
	} else if ($ae === "string") {
		$af = "a string";
	} else if ($ae === "array") {
		$af = "an array";
	} else {
		$af = "an object";
	}
	return $af;
}
function begin_list2(self) {
	const subject = take(self);
	let $ag = null;
	if (expect(self, subject, "array", "an array")) {
		const elements = subject;
		self[2].push(self[0].length);
		let index = elements.length;
		while (index > 0) {
			index = index - 1;
			self[0].push(__clone(__at(elements, index, "std/src/json.vl:669:21")));
		}
		$ag = as_i32(elements.length);
	} else {
		$ag = 0;
	}
	return $ag;
}
function end_list2(self) {
	const $an = __list_pop(self[2]);
	let $ao = null;
	if ($an[0] === 0) {
		const mark = $an[1];
		if (ok(self) && self[0].length > mark) {
			const unread = self[0].length - mark;
			report(self, "a list had " + unread + " element(s) left unread");
		}
		$ao = undefined;
	} else {
		$ao = undefined;
	}
	return $ao;
}
function str_value2(self) {
	const value2 = take(self);
	let $am = null;
	if (expect(self, value2, "string", "a string")) {
		$am = String(value2);
	} else {
		$am = "";
	}
	return $am;
}
function i32_value2(self) {
	const value2 = take(self);
	let $ak = null;
	if (expect_integer(self, value2, true)) {
		$ak = Number(value2);
	} else {
		$ak = 0;
	}
	return $ak;
}
function fail(self, reason) {
	report(self, reason);
}
function failed(self) {
	return __clone(self[1]);
}
function opened_reader(text) {
	const $W = __try_parse_json(text);
	let $X = null;
	if ($W[0] === 0) {
		const root = $W[1];
		$X = new3(root);
	} else {
		let reader = new3(JSON.parse("null"));
		report(reader, "malformed JSON");
		$X = reader;
	}
	return $X;
}
function name(self) {
	let name3 = "";
	for (const step of self[0]) {
		name3 = name3 + spelled(step, name3 === "");
	}
	return name3;
}
function steps(self) {
	return __clone(self[0]);
}
function eq2(self, other) {
	return eq(__hash(self[0]), __hash(other[0]));
}
function may_miss(self) {
	const $A = self[3];
	return !($A[0] === 0);
}
function spelled(step, leads) {
	const $o = step[3];
	let $p = null;
	if ($o[0] === 0) {
		let $q = null;
		if (leads) {
			$q = step[2];
		} else {
			$q = "." + step[2];
		}
		$p = $q;
	} else if ($o[0] === 1) {
		const position = $o[1];
		const width = $o[2];
		let $r = null;
		if (width > 1) {
			$r = "::" + step[2] + "." + position;
		} else {
			$r = "::" + step[2];
		}
		$p = $r;
	} else if ($o[0] === 2) {
		$p = "[" + step[1] + "]";
	} else {
		const hash = $o[1];
		$p = "[" + JSON.stringify(hash) + "]";
	}
	return $p;
}
function locate(shape, path2) {
	const parts = steps(path2);
	if (parts.length === 0) {
		return [ 1 ];
	}
	let at = 0;
	let nodes = [  ];
	let total = true;
	for (const step of parts) {
		nodes.push(at);
		const $y = next_node(__at(shape[0], at, "std/src/key/erased.vl:226:19"), step);
		let $z = null;
		if ($y[0] === 0) {
			const next = $y[1];
			$z = at = next;
		} else {
			return [ 1 ];
		}
		$z;
		if (may_miss(step)) {
			total = false;
		}
	}
	nodes.push(at);
	return [ 0, [ nodes, total ] ];
}
function next_node(node, step) {
	const $w = step[3];
	let $x = null;
	if ($w[0] === 0) {
		if (node[0] !== FORM_STRUCT || step[1] >= node[2].length) {
			return [ 1 ];
		}
		const name3 = __at(node[2], step[1], "std/src/key/erased.vl:245:15");
		if (name3 === "" || name3 !== step[2] || node[1] !== step[0]) {
			return [ 1 ];
		}
		$x = [ 0, __at(node[3], step[1], "std/src/key/erased.vl:249:9") ];
	} else if ($w[0] === 1) {
		const slot = $w[1];
		const width = $w[2];
		if (node[0] !== FORM_ENUM || step[1] >= node[2].length) {
			return [ 1 ];
		}
		const name4 = __at(node[2], step[1], "std/src/key/erased.vl:255:15");
		if (name4 === "" || name4 !== step[2] || node[1] !== step[0] || __at(node[4], step[1], "std/src/key/erased.vl:259:8") !== width || slot >= width) {
			return [ 1 ];
		}
		const start = payload_start(node, step[1]);
		$x = [ 0, __at(node[3], start + slot, "std/src/key/erased.vl:264:9") ];
	} else if ($w[0] === 2) {
		const fits = node[0] === FORM_LIST || node[0] === FORM_ARRAY && step[1] < node[5];
		if (!(fits) || step[0] !== "" || step[2] !== "") {
			return [ 1 ];
		}
		$x = [ 0, __at(node[3], 0, "std/src/key/erased.vl:271:9") ];
	} else {
		const hash = $w[1];
		if (node[0] !== FORM_MAP || !(hash_fits(node[5], hash)) || step[1] !== 0 || step[0] !== "" || step[2] !== "") {
			return [ 1 ];
		}
		$x = [ 0, __at(node[3], 0, "std/src/key/erased.vl:281:9") ];
	}
	return $x;
}
function payload_start(node, variant) {
	let start = 0;
	let index = 0;
	while (index < variant) {
		start = start + __at(node[4], index, "std/src/key/erased.vl:291:12");
		index = index + 1;
	}
	return start;
}
function hash_fits(kinds, hash) {
	const text = JSON.stringify(hash);
	if (text === "") {
		return false;
	}
	const lead = text.charCodeAt(0);
	let $m = null;
	if (lead === 34) {
		$m = 1;
	} else if (lead === 116 || lead === 102) {
		$m = 4;
	} else if (lead === 110) {
		$m = 0;
	} else {
		$m = 2;
	}
	const kind = $m;
	return kind !== 0 && Math.trunc(kinds / kind) % 2 === 1;
}
function parse_path(shape, text) {
	const length = text.length;
	let parts = [  ];
	let at = 0;
	let cursor = 0;
	while (cursor < length) {
		const node = __at(shape[0], at, "std/src/key/erased.vl:333:14");
		if (node[0] === FORM_STRUCT) {
			if (parts.length > 0) {
				if (text.charCodeAt(cursor) !== 46) {
					return [ 1 ];
				}
				cursor = cursor + 1;
			}
			const end = name_end(text, cursor);
			const name3 = __substring(text, cursor, end);
			const $b = position_of(node[2], name3);
			if ($b[0] === 1) {
				return $b;
			}
			const index = $b[1];
			parts.push([ node[1], index, name3, [ 0 ] ]);
			at = __at(node[3], index, "std/src/key/erased.vl:345:9");
			cursor = end;
		} else if (node[0] === FORM_ENUM) {
			if (cursor + 2 > length || __substring(text, cursor, cursor + 2) !== "::") {
				return [ 1 ];
			}
			const end2 = name_end(text, cursor + 2);
			const name4 = __substring(text, cursor + 2, end2);
			const $c = position_of(node[2], name4);
			if ($c[0] === 1) {
				return $c;
			}
			const variant = $c[1];
			const width = __at(node[4], variant, "std/src/key/erased.vl:354:16");
			if (width === 0) {
				return [ 1 ];
			}
			cursor = end2;
			let slot = 0;
			if (width > 1) {
				if (cursor >= length || text.charCodeAt(cursor) !== 46) {
					return [ 1 ];
				}
				const digits = digits_end(text, cursor + 1);
				const $d = read_number(__substring(text, cursor + 1, digits));
				if ($d[0] === 1) {
					return $d;
				}
				slot = $d[1];
				if (slot >= width) {
					return [ 1 ];
				}
				cursor = digits;
			}
			parts.push([ node[1], variant, name4, [ 1, slot, width ] ]);
			const start = payload_start(node, variant);
			at = __at(node[3], start + slot, "std/src/key/erased.vl:378:9");
		} else if (node[0] === FORM_LIST || node[0] === FORM_ARRAY || node[0] === FORM_MAP) {
			if (text.charCodeAt(cursor) !== 91) {
				return [ 1 ];
			}
			const $f = bracket_end(text, cursor + 1);
			if ($f[0] === 1) {
				return $f;
			}
			const close2 = $f[1];
			const inside = __substring(text, cursor + 1, close2);
			if (node[0] === FORM_MAP) {
				const $l = hash_of_text(inside);
				if ($l[0] === 1) {
					return $l;
				}
				const hash = $l[1];
				if (!(hash_fits(node[5], hash))) {
					return [ 1 ];
				}
				parts.push([ "", 0, "", [ 3, hash ] ]);
			} else {
				const $n = read_number(inside);
				if ($n[0] === 1) {
					return $n;
				}
				const index2 = $n[1];
				if (node[0] === FORM_ARRAY && index2 >= node[5]) {
					return [ 1 ];
				}
				parts.push([ "", index2, "", [ 2 ] ]);
			}
			at = __at(node[3], 0, "std/src/key/erased.vl:403:9");
			cursor = close2 + 1;
		} else {
			return [ 1 ];
		}
	}
	if (parts.length === 0) {
		return [ 1 ];
	}
	const path2 = [ parts ];
	if (name(path2) !== text) {
		return [ 1 ];
	}
	return [ 0, path2 ];
}
function position_of(names, name3) {
	if (name3 === "") {
		return [ 1 ];
	}
	let index = 0;
	for (const candidate of names) {
		if (candidate === name3) {
			return [ 0, index ];
		}
		index = index + 1;
	}
	return [ 1 ];
}
function name_end(text, start) {
	let end = start;
	while (end < text.length) {
		const code = text.charCodeAt(end);
		const letter = code >= 97 && code <= 122 || code >= 65 && code <= 90;
		if (!(letter || code >= 48 && code <= 57 || code === 95)) {
			return end;
		}
		end = end + 1;
	}
	return end;
}
function digits_end(text, start) {
	let end = start;
	while (end < text.length) {
		const code = text.charCodeAt(end);
		if (code < 48 || code > 57) {
			return end;
		}
		end = end + 1;
	}
	return end;
}
function read_number(digits) {
	const length = digits.length;
	if (length === 0 || length > 15 || digits_end(digits, 0) !== length) {
		return [ 1 ];
	}
	let value2 = 0;
	let index = 0;
	while (index < length) {
		value2 = value2 * 10 + as_usize2(digits.charCodeAt(index) - 48);
		index = index + 1;
	}
	return [ 0, value2 ];
}
function bracket_end(text, start) {
	let cursor = start;
	let $e = null;
	if (cursor < text.length && text.charCodeAt(cursor) === 34) {
		cursor = cursor + 1;
		let escaped = false;
		let closed = false;
		while (!(closed) && cursor < text.length) {
			const code = text.charCodeAt(cursor);
			if (escaped) {
				escaped = false;
			} else if (code === 92) {
				escaped = true;
			} else if (code === 34) {
				closed = true;
			}
			cursor = cursor + 1;
		}
		if (!(closed)) {
			return [ 1 ];
		}
		$e = undefined;
	}
	$e;
	while (cursor < text.length) {
		if (text.charCodeAt(cursor) === 93) {
			return [ 0, cursor ];
		}
		cursor = cursor + 1;
	}
	return [ 1 ];
}
function hash_of_text(text) {
	const $g = __try_parse_json(text);
	if ($g[0] === 1) {
		return $g;
	}
	const value2 = $g[1];
	const kind = __json_kind(value2);
	let $h = null;
	if (kind === "string") {
		$h = [ 0, __hash(String(value2)) ];
	} else if (kind === "boolean") {
		$h = [ 0, __hash(Boolean(value2)) ];
	} else if (kind === "number") {
		const $j = from_json_value(value2);
		let $k = null;
		if ($j[0] === 0) {
			const number = $j[1];
			$k = [ 0, __hash(number) ];
		} else {
			$k = [ 1 ];
		}
		$h = $k;
	} else {
		$h = [ 1 ];
	}
	return $h;
}
function wire_position(index) {
	let $T = null;
	if (index < WIRE_POSITIONS) {
		$T = as_i32(index);
	} else {
		$T = -(1);
	}
	return $T;
}
function refused() {
	return [ [ [ "", 4294967295, "", [ 2 ] ] ] ];
}
function fold_unsigned(value2, modulus) {
	const truncated = Math.trunc(value2);
	const wrapped = truncated % modulus;
	let $P = null;
	if (wrapped < 0) {
		$P = wrapped + modulus;
	} else {
		$P = wrapped;
	}
	return $P;
}
function saturate_unsigned(value2) {
	const truncated = Math.trunc(value2);
	let $ar = null;
	if (truncated > 0) {
		$ar = truncated;
	} else {
		$ar = 0;
	}
	return $ar;
}
function fold_signed(value2, modulus, half) {
	const wrapped = fold_unsigned(value2, modulus);
	let $Q = null;
	if (wrapped >= half) {
		$Q = wrapped - modulus;
	} else {
		$Q = wrapped;
	}
	return $Q;
}
function as_usize(self) {
	const widened = Number(self);
	return Number(saturate_unsigned(widened));
}
function as_usize2(self) {
	const widened = Number(self);
	return Number(Math.trunc(widened));
}
function as_i32(self) {
	const widened = Number(self);
	return Number(fold_signed(widened, 4294967296, 2147483648));
}
const $a = [ [ [ 1, "any-keys.vl::Task", [ "title", "meta", "tags" ], [ 1, 2, 3 ], [  ], 0 ], [ 0, "", [  ], [  ], [  ], 0 ], [ 1, "any-keys.vl::Meta", [ "owner", "stars" ], [ 1, 4 ], [  ], 0 ], [ 3, "", [  ], [ 1 ], [  ], 0 ], [ 0, "", [  ], [  ], [  ], 0 ] ] ];
function parse(text) {
	const $s = parse_path($a, text);
	let $t = null;
	if ($s[0] === 0) {
		const path2 = $s[1];
		$t = [ 0, [ path2 ] ];
	} else {
		$t = [ 1 ];
	}
	return $t;
}
function unwrap(self, caller) {
	const $u = self;
	let $v = null;
	if ($u[0] === 0) {
		const x = $u[1];
		$v = x;
	} else {
		$v = (() => {
			throw __panic("expected Some but got None", caller);
		})();
	}
	return $v;
}
function typed(self) {
	const $B = locate($a, self[0]);
	let $C = null;
	if ($B[0] === 0) {
		const found = $B[1];
		let $D = null;
		if (found[1] && __at(found[0], found[0].length - 1, "std/src/key/erased.vl:108:41") === 1) {
			$D = [ 0, [ self[0] ] ];
		} else {
			$D = [ 1 ];
		}
		$C = $D;
	} else {
		$C = [ 1 ];
	}
	return $C;
}
const $G = [ [ [ [ "any-keys.vl::Task", 1, "meta", [ 0 ] ], [ "any-keys.vl::Meta", 0, "owner", [ 0 ] ] ] ] ];
function eq3(self, other) {
	return eq2(self[0], other[0]);
}
function maybe_typed(self) {
	const $J = locate($a, self[0]);
	let $K = null;
	if ($J[0] === 0) {
		const found = $J[1];
		let $L = null;
		if (__at(found[0], found[0].length - 1, "std/src/key/erased.vl:121:26") === 1) {
			$L = [ 0, [ self[0] ] ];
		} else {
			$L = [ 1 ];
		}
		$K = $L;
	} else {
		$K = [ 1 ];
	}
	return $K;
}
function all() {
	const shape = $a;
	const root = __at(shape[0], 0, "std/src/key/erased.vl:62:14");
	let keys = [  ];
	if (root[0] !== FORM_STRUCT) {
		return keys;
	}
	let index = 0;
	for (const name3 of root[2]) {
		if (name3 !== "") {
			const step = [ root[1], index, name3, [ 0 ] ];
			keys.push([ [ [ step ] ] ]);
		}
		index = index + 1;
	}
	return keys;
}
function name2(self) {
	return name(self[0]);
}
function map(self, fn) {
	let result2 = [  ];
	for (const item of self) {
		result2.push(fn(item));
	}
	return result2;
}
const $O = [ [ [ [ "any-keys.vl::Task", 1, "meta", [ 0 ] ], [ "any-keys.vl::Meta", 1, "stars", [ 0 ] ] ] ] ];
function path(self) {
	return __clone(self[0]);
}
function describe(self, serializer) {
	i32_value(serializer, as_i32(self));
}
function describe_path(path2, serializer) {
	const parts = steps(path2);
	begin_list(serializer, as_i32(parts.length));
	for (const step of parts) {
		const $R = step[3];
		let $S = null;
		if ($R[0] === 0) {
			begin_list(serializer, 2);
			i32_value(serializer, 0);
			describe(step[1], serializer);
			$S = undefined;
		} else if ($R[0] === 1) {
			const slot = $R[1];
			begin_list(serializer, 3);
			i32_value(serializer, 1);
			describe(step[1], serializer);
			describe(slot, serializer);
			$S = undefined;
		} else if ($R[0] === 2) {
			begin_list(serializer, 2);
			i32_value(serializer, 2);
			i32_value(serializer, wire_position(step[1]));
			$S = undefined;
		} else {
			const hash = $R[1];
			begin_list(serializer, 2);
			i32_value(serializer, 3);
			str_value(serializer, JSON.stringify(hash));
			$S = undefined;
		}
		$S;
		end_list(serializer);
	}
	end_list(serializer);
}
function describe2(self, serializer) {
	describe_path(path(self), serializer);
}
function encode_json(value2) {
	let writer = new2();
	describe2(value2, writer);
	return result(writer);
}
function rebuild_step(node, deserializer) {
	const length = begin_list2(deserializer);
	const kind = i32_value2(deserializer);
	let $al = null;
	if (kind === 1) {
		$al = 3;
	} else {
		$al = 2;
	}
	const expected = $al;
	if (length !== expected || kind < 0 || kind > 3) {
		return [ 1 ];
	}
	if (kind === 3) {
		const text = str_value2(deserializer);
		end_list2(deserializer);
		const $ap = hash_of_text(text);
		if ($ap[0] === 1) {
			return $ap;
		}
		const hash = $ap[1];
		if (node[0] !== FORM_MAP || !(hash_fits(node[5], hash)) || JSON.stringify(hash) !== text) {
			return [ 1 ];
		}
		return [ 0, [ "", 0, "", [ 3, hash ] ] ];
	}
	const first = i32_value2(deserializer);
	let $aq = null;
	if (kind === 1) {
		$aq = i32_value2(deserializer);
	} else {
		$aq = 0;
	}
	const second = $aq;
	end_list2(deserializer);
	if (first < 0 || second < 0) {
		return [ 1 ];
	}
	const index = as_usize(first);
	if (kind === 2) {
		const held = node[0] === FORM_LIST || node[0] === FORM_ARRAY && index < node[5];
		if (held && index < WIRE_POSITIONS) {
			return [ 0, [ "", index, "", [ 2 ] ] ];
		}
		return [ 1 ];
	}
	if (index >= node[2].length || __at(node[2], index, "std/src/key/erased.vl:672:34") === "") {
		return [ 1 ];
	}
	const name3 = __at(node[2], index, "std/src/key/erased.vl:675:13");
	if (kind === 0) {
		if (node[0] !== FORM_STRUCT) {
			return [ 1 ];
		}
		return [ 0, [ node[1], index, name3, [ 0 ] ] ];
	}
	const slot = as_usize(second);
	if (node[0] !== FORM_ENUM || slot >= __at(node[4], index, "std/src/key/erased.vl:683:39")) {
		return [ 1 ];
	}
	return [ 0, [ node[1], index, name3, [ 1, slot, __at(node[4], index, "std/src/key/erased.vl:690:34") ] ] ];
}
function rebuild_path(shape, deserializer) {
	const count = begin_list2(deserializer);
	if (count <= 0) {
		fail(deserializer, "a key has at least one step");
		return [ 1 ];
	}
	let parts = [  ];
	let nodes = [  ];
	let total = true;
	let at = 0;
	let read = 0;
	while (read < count) {
		const $ah = failed(deserializer);
		if ($ah[0] === 0) {
			return [ 1 ];
		}
		const node = __at(shape[0], at, "std/src/key/erased.vl:609:14");
		const $as = rebuild_step(node, deserializer);
		let $at = null;
		if ($as[0] === 0) {
			const step = $as[1];
			nodes.push(at);
			const $au = next_node(node, step);
			let $av = null;
			if ($au[0] === 0) {
				const next = $au[1];
				$av = at = next;
			} else {
				fail(deserializer, "a key\'s step " + read + " names no place of its root");
				return [ 1 ];
				$av = undefined;
			}
			$av;
			if (may_miss(step)) {
				total = false;
			}
			parts.push(step);
			$at = undefined;
		} else {
			fail(deserializer, "a key\'s step " + read + " names no place of its root");
			return [ 1 ];
			$at = undefined;
		}
		$at;
		read = read + 1;
	}
	end_list2(deserializer);
	const $aw = failed(deserializer);
	if ($aw[0] === 0) {
		return [ 1 ];
	}
	nodes.push(at);
	return [ 0, [ [ parts ], [ nodes, total ] ] ];
}
function rebuild(deserializer) {
	const $ax = rebuild_path($a, deserializer);
	let $ay = null;
	if ($ax[0] === 0) {
		const read = $ax[1];
		const found = read[1];
		const ends_at_field = __at(found[0], found[0].length - 1, "std/src/key/erased.vl:716:25") === 4;
		if (found[1] && ends_at_field) {
			return [ read[0] ];
		}
		const $aA = deserializer;
		let $az = null;
		if (ends_at_field) {
			$az = "the key `" + name(read[0]) + "` may miss, and a `Key` always reaches its place: read it as a `MaybeKey`";
		} else {
			$az = "the key `" + name(read[0]) + "` reaches a place of another type";
		}
		fail($aA, $az);
		$ay = undefined;
	} else {
		$ay = undefined;
	}
	$ay;
	return [ refused() ];
}
function decode_json(text) {
	let reader = opened_reader(text);
	const value2 = rebuild(reader);
	const $aB = reader[1];
	let $aC = null;
	if ($aB[0] === 1) {
		$aC = [ 0, value2 ];
	} else {
		const reason = $aB[1];
		$aC = [ 1, reason ];
	}
	return $aC;
}
function unwrap2(self, caller) {
	const $aD = self;
	let $aE = null;
	if ($aD[0] === 0) {
		const x = __clone($aD[1]);
		$aE = x;
	} else {
		$aE = (() => {
			throw __panic("called `unwrap` on an `Err` value", caller);
		})();
	}
	return $aE;
}
function __show_str(value2) {
	return __dbg_str(value2);
}
function __show_Option_str(value2) {
	if (value2[0] === 0) {
		return __dbg_group("Some(", ")", false, [ [ "", __show_str(value2[1]) ] ]);
	}
	return "None";
}
function __show_List_str(value2) {
	return __dbg_list(value2, __show_str, true);
}
function __show_usize(value2) {
	return "" + value2;
}
function __show_Hash(value2) {
	return "<Hash>";
}
function __show_StepKind(value2) {
	if (value2[0] === 0) {
		return "StepKind::Field";
	}
	if (value2[0] === 1) {
		return __dbg_group("StepKind::Variant(", ")", false, [ [ "", __show_usize(value2[1]) ], [ "", __show_usize(value2[2]) ] ]);
	}
	if (value2[0] === 2) {
		return "StepKind::Position";
	}
	return __dbg_group("StepKind::Entry(", ")", false, [ [ "", __show_Hash(value2[1]) ] ]);
}
function __show_KeyStep(value2) {
	return __dbg_group("KeyStep {", "}", true, [ [ "owner = ", __show_str(value2[0]) ], [ "index = ", __show_usize(value2[1]) ], [ "name = ", __show_str(value2[2]) ], [ "kind = ", __show_StepKind(value2[3]) ] ]);
}
function __show_List_KeyStep(value2) {
	return __dbg_list(value2, __show_KeyStep);
}
function __show_KeyPath(value2) {
	return __dbg_group("KeyPath {", "}", true, [ [ "parts = ", __show_List_KeyStep(value2[0]) ] ]);
}
function __show_Key_Task_i32(value2) {
	return __dbg_group("Key {", "}", true, [ [ "erased = ", __show_KeyPath(value2[0]) ] ]);
}
function __show_Result_Key_Task_i32_str(value2) {
	if (value2[0] === 0) {
		return __dbg_group("Ok(", ")", false, [ [ "", __show_Key_Task_i32(value2[1]) ] ]);
	}
	return __dbg_group("Err(", ")", false, [ [ "", __show_str(value2[1]) ] ]);
}
const FORM_STRUCT = 1;
const FORM_ENUM = 2;
const FORM_LIST = 3;
const FORM_ARRAY = 4;
const FORM_MAP = 5;
const WIRE_POSITIONS = 2147483647;
let task = [ "t", [ "ada", 1 ], [ "a", "b" ] ];
const owner = unwrap(typed(unwrap(parse("meta.owner"), "any-keys.vl:25:48")), "any-keys.vl:25:70");
assert(eq3(owner, $G), "the typed key is the literal", "any-keys.vl:26:2");
__key_put(task, owner, "bo");
console.log(task[1][0]);
const $I = typed(unwrap(parse("meta.stars"), "any-keys.vl:29:42"));
console.log($I[0] === 1);
console.log(__dbg_flat(__show_Option_str(__mkey_get(task, unwrap(maybe_typed(unwrap(parse("tags[1]"), "any-keys.vl:30:39")), "any-keys.vl:30:67"), 0))));
console.log(__dbg_flat(__show_List_str(map(all(), (key) => {
	return name2(key);
}))));
console.log(encode_json($O));
const back = unwrap2(decode_json("[[0,1],[0,1]]"), "any-keys.vl:33:58");
__key_put(task, back, __key_at(task, back) + 1);
console.log(String(task[1][1]));
const refused2 = decode_json("[[0,1],[0,0]]");
console.log(__dbg_flat(__show_Result_Key_Task_i32_str(refused2)));
//# sourceMappingURL=any-keys.mjs.map
