function __hash(value) {
	return (typeof value === "object" && value !== null) ? JSON.stringify(value) : value;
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
function debug(self) {
	const digits = "0123456789abcdef";
	const length = self.length;
	let out = "\"";
	let start = 0;
	let index = 0;
	while (index < length) {
		const unit = self.charCodeAt(index);
		if (unit < 32 || unit === 34 || unit === 92 || unit === 127) {
			const low = as_usize(unit % 16);
			const high = as_usize(Math.trunc(unit / 16));
			let $n = null;
			if (unit === 92) {
				$n = "\\\\";
			} else if (unit === 34) {
				$n = "\\\"";
			} else if (unit === 10) {
				$n = "\\n";
			} else if (unit === 9) {
				$n = "\\t";
			} else if (unit === 13) {
				$n = "\\r";
			} else if (unit === 0) {
				$n = "\\0";
			} else if (high === 0) {
				$n = "\\u{" + __substring(digits, low, low + 1) + "}";
			} else {
				$n = "\\u{" + __substring(digits, high, high + 1) + __substring(digits, low, low + 1) + "}";
			}
			const escaped = $n;
			out = out + __substring(self, start, index) + escaped;
			start = index + 1;
		}
		index = index + 1;
	}
	return out + __substring(self, start, length) + "\"";
}
function eq(self, b) {
	return self === b;
}
function assert(condition, message, caller) {
	let $d = null;
	if (!(condition)) {
		$d = (() => {
			throw __panic(message, caller);
		})();
	}
	return $d;
}
function name(self) {
	let name3 = "";
	for (const step of self[0]) {
		name3 = name3 + spelled(step, name3 === "");
	}
	return name3;
}
function eq2(self, other2) {
	return eq(__hash(self[0]), __hash(other2[0]));
}
function spelled(step, leads) {
	const $j = step[3];
	let $k = null;
	if ($j[0] === 0) {
		let $l = null;
		if (leads) {
			$l = step[2];
		} else {
			$l = "." + step[2];
		}
		$k = $l;
	} else if ($j[0] === 1) {
		const position = $j[1];
		const width = $j[2];
		let $m = null;
		if (width > 1) {
			$m = "::" + step[2] + "." + position;
		} else {
			$m = "::" + step[2];
		}
		$k = $m;
	} else if ($j[0] === 2) {
		$k = "[" + step[1] + "]";
	} else {
		const hash = $j[1];
		$k = "[" + JSON.stringify(hash) + "]";
	}
	return $k;
}
function as_usize(self) {
	const widened = Number(self);
	return Number(Math.trunc(widened));
}
function debug2(self) {
	return "Meta { owner = " + debug(self[0]) + " }";
}
function eq3(self, other2) {
	return self[0] === other2[0];
}
const $a = [ [ [ [ "field-family.vl::Task", 0, "title", [ 0 ] ] ] ] ];
const $b = [ [ [ [ "field-family.vl::Task", 1, "done", [ 0 ] ] ] ] ];
const $c = [ [ [ [ "field-family.vl::Task", 2, "meta", [ 0 ] ] ] ] ];
function eq4(self, other2) {
	return eq2(self[0], other2[0]);
}
function fields_equal(a, b, fields2) {
	let same = true;
	for (const $e of [ 0, 1, 2 ]) {
		if ($e === 0) {
			const key = fields2[0];
			if (__key_at(a, key) !== __key_at(b, key)) {
				same = false;
			}
		} else if ($e === 1) {
			const key = fields2[1];
			if (__key_at(a, key) !== __key_at(b, key)) {
				same = false;
			}
		} else if ($e === 2) {
			const key = fields2[2];
			if (!(eq3(__key_at(a, key), __key_at(b, key)))) {
				same = false;
			}
		}
	}
	return same;
}
const $f = [ [ [ [ "field-family.vl::One", 0, "only", [ 0 ] ] ] ] ];
function fields_equal2(a, b, fields2) {
	let same = true;
	for (const $g of [ 0 ]) {
		if ($g === 0) {
			const key = fields2[0];
			if (__key_at(a, key) !== __key_at(b, key)) {
				same = false;
			}
		}
	}
	return same;
}
function fields_equal3(a, b, fields2) {
	let same = true;
	for (const $h of [  ]) {

	}
	return same;
}
function name2(self) {
	return name(self[0]);
}
function debug_fields(s, fields2) {
	let out = "";
	for (const $i of [ 0, 1, 2 ]) {
		if ($i === 0) {
			const key = fields2[0];
			out = out + ("" + name2(key) + "=" + debug(__key_at(s, key)) + ";");
		} else if ($i === 1) {
			const key = fields2[1];
			out = out + ("" + name2(key) + "=" + JSON.stringify(__key_at(s, key)) + ";");
		} else if ($i === 2) {
			const key = fields2[2];
			out = out + ("" + name2(key) + "=" + debug2(__key_at(s, key)) + ";");
		}
	}
	return out;
}
function debug_fields2(s, fields2) {
	let out = "";
	for (const $o of [ 0 ]) {
		if ($o === 0) {
			const key = fields2[0];
			out = out + ("" + name2(key) + "=" + JSON.stringify(__key_at(s, key)) + ";");
		}
	}
	return out;
}
const fields = [ $a, $b, $c ];
assert(eq4(fields[0], $a), "the family\'s first key is the literal", "field-family.vl:51:2");
let task = [ "t", false, [ "ada" ] ];
__key_put(task, fields[1], true);
console.log(task[1]);
const other = [ "t", true, [ "bo" ] ];
console.log(fields_equal(task, task, fields));
console.log(fields_equal(task, other, [ $a, $b, $c ]));
console.log(fields_equal2([ 1 ], [ 1 ], [ $f ]));
console.log(fields_equal3([  ], [  ], [  ]));
console.log(debug_fields(task, fields));
console.log(debug_fields2([ 2 ], [ $f ]));
//# sourceMappingURL=field-family.mjs.map
