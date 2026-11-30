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
function __hash(value) {
	return (typeof value === "object" && value !== null) ? JSON.stringify(value) : value;
}
function __insert_at(list, index, value, location) {
	if (index >= 0 && index < list.length) return void list.splice(index, 0, value);
	if (index === list.length) return void list.push(value);
	throw __panic("index out of bounds: the length is " + list.length + " but the index is " + index, location);
}
function __key_at(value, key) {
	const parts = key[0][0];
	for (let at = 0; at < parts.length; at++) value = value[parts[at][1]];
	return value;
}
function __key_at_step(value, key, step) {
	return step >= 0 ? value[step] : __key_at(value, key);
}
function __key_step(key) {
	const parts = key[0][0];
	return parts.length === 1 ? parts[0][1] : -1;
}
function __key_view(value, key) {
	const parts = key[0][0];
	const last = parts.length - 1;
	for (let at = 0; at < last; at++) value = value[parts[at][1]];
	return [ value, parts[last][1] ];
}
function __key_view_at(value, key, step) {
	return step >= 0 ? [ value, step ] : __key_view(value, key);
}
function __list_get(list, index) {
	return index >= 0 && index < list.length ? [ 0, __clone(list[index]) ] : [ 1 ];
}
function __list_pop(list) {
	return list.length === 0 ? [ 1 ] : [ 0, list.pop() ];
}
function __map_get(map, key) {
	return map.has(key) ? [ 0, __clone(map.get(key)) ] : [ 1 ];
}
function __map_keys(map) {
	return [ ...map.keys() ].map(__clone);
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
function __mkey_put(value, key, field) {
	const place = __mkey_reach(value, key);
	if (place === null) return false;
	place[0][place[1]] = field;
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
function __nmap_insert(table, hash, key, value) {
	__nmap_settle(table);
	const entry = table[0].get(hash);
	if (entry === undefined) table[0].set(hash, [ key, [ 0, value ] ]);
	else {
		entry[0] = key;
		if (entry[1][0] !== 0 || entry[1][1] !== value) entry[1] = [ 0, value ];
	}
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
let __shared_identity_next = 1;
function __shared_identity(cell) {
	return cell.__id ??= __shared_identity_next++;
}
function __shared_new(value) {
	return { v: value };
}
function __with_finally(body, after) {
	try {
		body();
	} finally {
		after();
	}
}
function eq(self, b) {
	return self === b;
}
function hash(self) {
	return __hash(self);
}
function hash2(self) {
	return __hash(self);
}
function assert(condition, message, caller) {
	let $g = null;
	if (!(condition)) {
		$g = (() => {
			throw __panic(message, caller);
		})();
	}
	return $g;
}
function name(self) {
	let name3 = "";
	for (const step of self[0]) {
		name3 = name3 + spelled(step, name3 === "");
	}
	return name3;
}
function eq2(self, other) {
	return eq(__hash(self[0]), __hash(other[0]));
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
		const hash3 = $o[1];
		$p = "[" + JSON.stringify(hash3) + "]";
	}
	return $p;
}
function saturate_unsigned(value) {
	const truncated = Math.trunc(value);
	let $an = null;
	if (truncated > 0) {
		$an = truncated;
	} else {
		$an = 0;
	}
	return $an;
}
function as_usize(self) {
	const widened = Number(self);
	return Number(saturate_unsigned(widened));
}
function eq3(self, b) {
	const $b = self;
	let $e = null;
	if ($b[0] === 0) {
		const $c = b;
		let $d = null;
		if ($c[0] === 0) {
			$d = $b[1] === $c[1];
		} else {
			$d = false;
		}
		$e = $d;
	} else {
		const $f = b;
		$e = $f[0] === 1;
	}
	return $e;
}
function new2() {
	return [ __shared_new([  ]), __shared_new([  ]), __shared_new(new Map()), __shared_new(new Map()), __shared_new(false), __shared_new(false), __shared_new(false) ];
}
function is_quiescent(self) {
	return is_empty(self[0].v) && is_empty(self[1].v);
}
function enqueue(turn, subscribers) {
	for (const subscriber of subscribers) {
		const key = hash2(subscriber[0]);
		let $aw = null;
		if (subscriber[3]) {
			if (!(turn[3].v.has(key))) {
				turn[3].v.set(key, true);
				if (tracing.v) {
					trace_hooks.v[3](turn, subscriber[0]);
				}
				turn[1].v.push(__clone(subscriber));
			}
			$aw = undefined;
		} else if (!(turn[2].v.has(key))) {
			turn[2].v.set(key, true);
			if (tracing.v) {
				trace_hooks.v[3](turn, subscriber[0]);
			}
			let index = turn[0].v.length;
			while (index > 0 && __at(turn[0].v, index - 1, "std/src/reactive.vl:421:21")[0] > subscriber[0]) {
				index = index - 1;
			}
			__insert_at(turn[0].v, index, __clone(subscriber), "std/src/reactive.vl:424:25");
		}
		$aw;
	}
	if (turn[5].v && !(turn[6].v) && !(turn[4].v)) {
		turn[6].v = true;
		queueMicrotask(() => {
			turn[6].v = false;
			drain(turn);
			return;
		});
	}
}
function drain(turn) {
	if (!(turn[4].v)) {
		turn[4].v = true;
		draining_turns.v.push(__clone(turn));
		__with_finally(() => {
			let budget = 100000;
			while (!(is_quiescent(turn)) && budget > 0) {
				while (!(is_empty(turn[1].v)) && budget > 0) {
					const derivations = turn[1].v;
					turn[1].v = [  ];
					turn[3].v = new Map();
					for (const subscriber of derivations) {
						if (tracing.v) {
							trace_hooks.v[4](turn, subscriber);
						} else if (subscriber[2].v) {
							subscriber[1]();
						}
						budget = budget - 1;
					}
				}
				const wave = turn[0].v;
				turn[0].v = [  ];
				turn[2].v = new Map();
				for (const subscriber2 of wave) {
					if (tracing.v) {
						trace_hooks.v[4](turn, subscriber2);
					} else if (subscriber2[2].v) {
						subscriber2[1]();
					}
					budget = budget - 1;
				}
			}
			return;
		}, () => {
			__list_pop(draining_turns.v);
			turn[4].v = false;
			return;
		});
	}
}
function queue_wakes(turn, subscribers, traced, cause) {
	if (traced) {
		waking.v = [ 0, cause ];
		enqueue(turn, subscribers);
		waking.v = [ 1 ];
	} else {
		enqueue(turn, subscribers);
	}
}
function path_root() {
	return __shared_new([ [ 0, 0 ], [ 1 ], 0 ]);
}
function path_child(path, step) {
	const depth = path.v[2] + 1;
	return __shared_new([ step, [ 0, path ], depth ]);
}
function store_path_steps(path) {
	let steps = [  ];
	push_steps(path, steps);
	return steps;
}
function push_steps(path, into) {
	if (path.v[2] === 0) {
		return;
	}
	const $t = path.v[1];
	let $u = null;
	if ($t[0] === 0) {
		const above = $t[1];
		$u = push_steps(above, into);
	} else {
		$u = undefined;
	}
	$u;
	into.push(__clone(path.v[0]));
}
function empty_node() {
	let kids = [  ];
	let feeds = [  ];
	return __shared_new([ [ 1 ], kids, [ 1 ], feeds, [ 1 ], [ 1 ] ]);
}
function identity_at(root2, path) {
	return identity_of(root2, store_path_steps(path));
}
function identity_of(root2, path) {
	const key = __hash(path);
	const $v = root2.v[4];
	let $w = null;
	if ($v[0] === 0) {
		const held = $v[1];
		$w = held;
	} else {
		const made = __shared_new(new Map());
		root2.v[4] = [ 0, made ];
		$w = made;
	}
	const ids = $w;
	const $x = __map_get(ids.v, key);
	let $y = null;
	if ($x[0] === 0) {
		const held2 = $x[1];
		$y = held2;
	} else {
		const minted = fresh_identity();
		ids.v.set(key, minted);
		$y = minted;
	}
	return $y;
}
function store_kid(node, index) {
	const $P = node;
	let $Q = null;
	if ($P[0] === 1) {
		$Q = [ 1 ];
	} else {
		const held = $P[1];
		const $R = __list_get(held.v[1], index);
		let $S = null;
		if ($R[0] === 0) {
			const kid = $R[1];
			$S = kid;
		} else {
			$S = [ 1 ];
		}
		$Q = $S;
	}
	return $Q;
}
function store_keyed(node, hash3) {
	const $T = node;
	let $U = null;
	if ($T[0] === 1) {
		$U = [ 1 ];
	} else {
		const held = $T[1];
		const $V = held.v[2];
		let $W = null;
		if ($V[0] === 0) {
			const table = $V[1];
			$W = __map_get(table.v, hash3);
		} else {
			$W = [ 1 ];
		}
		$U = $W;
	}
	return $U;
}
function keyed_hashes(node) {
	const $aa = node;
	let $ab = null;
	if ($aa[0] === 1) {
		$ab = [  ];
	} else {
		const held = $aa[1];
		const $ac = held.v[2];
		let $ad = null;
		if ($ac[0] === 0) {
			const table = $ac[1];
			$ad = __map_keys(table.v);
		} else {
			$ad = [  ];
		}
		$ab = $ad;
	}
	return $ab;
}
function step_kid(node, step) {
	const $N = step;
	let $O = null;
	if ($N[0] === 0) {
		const index = $N[1];
		$O = store_kid(node, index);
	} else {
		const hash3 = $N[1];
		$O = store_keyed(node, hash3);
	}
	return $O;
}
function store_wake_me(node, changed, woken) {
	let $ak = null;
	if (changed) {
		const $ag = node;
		let $ah = null;
		if ($ag[0] === 1) {
			$ah = undefined;
		} else {
			const held = $ag[1];
			const $ai = held.v[0];
			let $aj = null;
			if ($ai[0] === 0) {
				const slot = $ai[1];
				$aj = woken[0].push(__clone(slot));
			} else {
				$aj = undefined;
			}
			$ah = $aj;
		}
		$ak = $ah;
	}
	return $ak;
}
function store_touch(node, touch, woken) {
	const $ae = node;
	let $af = null;
	if ($ae[0] === 1) {
		$af = undefined;
	} else {
		const held = $ae[1];
		for (const feed of held.v[3]) {
			feed[1](touch);
			enlist(woken, feed);
		}
		$af = undefined;
	}
	return $af;
}
function enlist(woken, feed) {
	for (const held of woken[1]) {
		if (held[0] === feed[0]) {
			return;
		}
	}
	woken[1].push(__clone(feed));
}
function store_wake_all(node, woken) {
	const $Y = node;
	let $Z = null;
	if ($Y[0] === 1) {
		$Z = undefined;
	} else {
		const held = $Y[1];
		for (const kid of held.v[1]) {
			store_wake_all(kid, woken);
		}
		for (const hash3 of keyed_hashes(node)) {
			store_wake_all(store_keyed(node, hash3), woken);
		}
		store_touch(node, [ 2 ], woken);
		store_wake_me(node, true, woken);
		$Z = undefined;
	}
	return $Z;
}
function flag_path(path, index) {
	return path_child(path_child(path, [ 0, 0 ]), [ 0, index ]);
}
function spine(root2, path) {
	let ancestors = [  ];
	let touches = [  ];
	let at = [ 0, root2 ];
	for (const step of path) {
		const $H = at;
		let $I = null;
		if ($H[0] === 0) {
			const held = $H[1];
			const $J = held.v[0];
			let $K = null;
			if ($J[0] === 0) {
				const slot = $J[1];
				$K = ancestors.push(__clone(slot));
			} else {
				$K = undefined;
			}
			$K;
			for (const feed of held.v[3]) {
				const $L = step;
				let $M = null;
				if ($L[0] === 1) {
					const hash3 = $L[1];
					$M = [ 0, __clone(hash3) ];
				} else {
					const _index = $L[1];
					$M = [ 2 ];
				}
				const touch = $M;
				touches.push([ __clone(feed), touch ]);
			}
			$I = undefined;
		} else {
			$I = undefined;
		}
		$I;
		at = step_kid(at, step);
	}
	return [ ancestors, touches, at, __clone(root2.v[5]) ];
}
function deliver(woken, $ar) {
	if (woken.length === 1) {
		notify(__at(woken, 0, "std/src/reactive/store_core.vl:483:3")[0], $ar);
	} else if (woken.length > 1) {
		batch(($aB) => {
			for (const slot of woken) {
				notify(slot[0], [ 0, $aB ]);
			}
			return;
		}, $ar);
	}
}
function touch_spine(touches, woken) {
	for (const touched of touches) {
		touched[0][1](touched[1]);
		enlist(woken, touched[0]);
	}
}
function fresh_identity() {
	return __shared_identity(__shared_new(0));
}
function new3() {
	const table = [ new Map(), undefined ];
	return [ table ];
}
function insert(self, key, value) {
	__nmap_insert(self[0], hash(key), __clone(key), __clone(value));
}
const $a = [ [ [ [ "partial-door.vl::Profile", 0, "nick", [ 0 ] ], [ "std/src/option.vl::Option", 0, "Some", [ 1, 0, 1 ] ] ] ] ];
function maybe(self, key) {
	return [ self[0], __clone(key) ];
}
function get(self) {
	return __mkey_get(self[0].v, self[1], 0);
}
const $h = [ [ [ [ "partial-door.vl::Profile", 1, "shape", [ 0 ] ], [ "partial-door.vl::Shape", 1, "Rect", [ 1, 1, 2 ] ] ] ] ];
const $i = [ [ [ [ "partial-door.vl::Profile", 1, "shape", [ 0 ] ], [ "partial-door.vl::Shape", 0, "Circle", [ 1, 0, 1 ] ] ] ] ];
const $j = [ [ [ [ "partial-door.vl::Profile", 2, "depth", [ 0 ] ], [ "std/src/option.vl::Option", 0, "Some", [ 1, 0, 1 ] ], [ "std/src/option.vl::Option", 0, "Some", [ 1, 0, 1 ] ] ] ] ];
function put(self, value) {
	return __mkey_put(self[0].v, self[1], value);
}
const $k = [ [ [ [ "partial-door.vl::Profile", 3, "scores", [ 0 ] ] ] ] ];
function eq4(self, other) {
	return eq2(self[0], other[0]);
}
function new4(value) {
	const cell = __shared_new(value);
	return [ empty_node(), path_root(), (f) => {
		return f(cell.v);
	}, (f) => {
		return f(cell.v);
	} ];
}
const $l = [ [ [ [ "partial-door.vl::App", 0, "owner", [ 0 ] ], [ "std/src/option.vl::Option", 0, "Some", [ 1, 0, 1 ] ] ] ] ];
function name2(self) {
	return name(self[0]);
}
function maybe_key_path(path, gate, key) {
	const parts = key[0][0];
	let at = path;
	let behind = gate;
	for (const step of parts) {
		const $m = step[3];
		let $n = null;
		if ($m[0] === 0) {
			at = path_child(at, [ 0, step[1] ]);
			$n = undefined;
		} else if ($m[0] === 1) {
			const position = $m[1];
			const width = $m[2];
			const child = step[1] + 1;
			behind = flag_path(at, child);
			at = path_child(at, [ 0, child ]);
			if (width > 1) {
				at = path_child(at, [ 0, position ]);
			}
			$n = undefined;
		} else if ($m[0] === 3) {
			const hash3 = $m[1];
			at = path_child(at, [ 1, __clone(hash3) ]);
			behind = flag_path(at, 1);
			at = path_child(at, [ 0, 1 ]);
			$n = undefined;
		} else {
			$n = (() => {
				throw __panic("a store handle cannot follow the list position in `" + name2(key) + "`: a position has no node of its own in a store (it shifts under a splice); read an element of a keyed list with `.by_key(key)`", "std/src/reactive/store_core.vl:1546:26");
			})();
		}
		$n;
	}
	return [ at, behind ];
}
function reach(self, key) {
	const $s = maybe_key_path(self[1], self[1], key);
	const path = $s[0];
	const gate = $s[1];
	const lend = self[2];
	const modify = self[3];
	return [ self[0], path, (f) => {
		return lend((held) => {
			__mkey_lend(held, key, f, 0);
			return;
		});
	}, (f) => {
		return modify((held) => {
			__mkey_lend(held, key, f, 0);
			return;
		});
	}, gate ];
}
function identity(self) {
	return [ 0, identity_at(self[0], self[1]) ];
}
const $z = [ [ [ [ "partial-door.vl::App", 0, "owner", [ 0 ] ] ] ] ];
function key_path(path, key) {
	const parts = key[0][0];
	if (parts.length === 1) {
		return path_child(path, [ 0, __at(parts, 0, "std/src/reactive/store_core.vl:1177:41")[1] ]);
	}
	let at = path;
	for (const step of parts) {
		at = path_child(at, [ 0, step[1] ]);
	}
	return at;
}
function field(self, key) {
	const key6$step = __key_step(key);
	const lend = self[2];
	const modify = self[3];
	return [ self[0], key_path(self[1], key), (f) => {
		return lend((held) => {
			return f(__key_at_step(held, key, key6$step));
		});
	}, (f) => {
		return modify((held) => {
			return f(__key_at_step(held, key, key6$step));
		});
	} ];
}
function variant(self, index, read, write) {
	const lend = self[2];
	const modify = self[3];
	return [ self[0], path_child(self[1], [ 0, index ]), (f) => {
		return lend((held) => {
			return read(held, f);
		});
	}, (f) => {
		return modify((held) => {
			return write(held, f);
		});
	}, flag_path(self[1], index) ];
}
function some(self) {
	return variant(self, 1, (held, f) => {
		const $A = held;
		let $B = null;
		if ($A[0] === 0) {
			const payload = $A[1];
			$B = f(payload);
		} else {
			$B = undefined;
		}
		return $B;
	}, (held, f) => {
		const $C = held;
		let $D = null;
		if ($C[0] === 0) {
			const payload = $C[1];
			$D = f(payload);
		} else {
			$D = undefined;
		}
		return $D;
	});
}
const $E = [ [ [ [ "partial-door.vl::Person", 0, "name", [ 0 ] ] ] ] ];
function field2(self, key) {
	const key8$step = __key_step(key);
	const lend = self[2];
	const modify = self[3];
	return [ self[0], key_path(self[1], key), (f) => {
		return lend((held) => {
			return f(__key_view_at(held, key, key8$step));
		});
	}, (f) => {
		return modify((held) => {
			return f(__key_view_at(held, key, key8$step));
		});
	}, self[4] ];
}
function is_empty(self) {
	return self.length === 0;
}
function is_none(self) {
	const $X = self;
	return $X[0] === 1;
}
function store_leaf_diff(self, other, node, need, woken) {
	if (!(need) && is_none(node)) {
		return false;
	}
	const changed = self[0][self[1]] !== other[0][other[1]];
	if (changed) {
		store_wake_all(node, woken);
	}
	return changed;
}
function store_diff(self, other, node, need, woken) {
	return store_leaf_diff(self, other, node, need, woken);
}
function trim(self) {
	let lowest = self[1].v;
	for (const cursor of self[3].v) {
		const at = cursor[1].v;
		if (at < lowest) {
			lowest = at;
		}
	}
	const base = self[2].v;
	if (lowest > base) {
		const dropped = lowest - base;
		let kept = [  ];
		let index = as_usize(dropped);
		const held = __clone(self[0].v);
		const length = held.length;
		while (index < length) {
			const $ao = __list_get(held, index);
			let $ap = null;
			if ($ao[0] === 0) {
				const op = $ao[1];
				$ap = kept.push(op);
			} else {
				$ap = undefined;
			}
			$ap;
			index = index + 1;
		}
		self[0].v = kept;
		self[2].v = lowest;
	}
}
function record(self, op) {
	trim(self);
	const next = self[1].v + 1;
	self[1].v = next;
	if (self[0].v.length >= self[4]) {
		self[0].v = [  ];
		self[2].v = next;
	} else {
		self[0].v.push(__clone(op));
	}
}
function last(self) {
	let $ax = null;
	if (is_empty(self)) {
		$ax = [ 1 ];
	} else {
		$ax = __list_get(self, self.length - 1);
	}
	return $ax;
}
function notify(self, $as) {
	const traced = tracing.v;
	let $at = null;
	if (traced) {
		$at = trace_hooks.v[2](__shared_identity(self[0]));
	} else {
		$at = "";
	}
	const cause = $at;
	const $au = $as;
	let $av = null;
	if ($au[0] === 0) {
		const turn = $au[1];
		$av = queue_wakes(turn, __clone(self[1].v), traced, cause);
	} else {
		const $ay = last(draining_turns.v);
		let $az = null;
		if ($ay[0] === 0) {
			const draining = $ay[1];
			$az = queue_wakes(draining, __clone(self[1].v), traced, cause);
		} else {
			for (const subscriber of __clone(self[1].v)) {
				let $aA = null;
				if (subscriber[2].v) {
					if (traced) {
						trace_hooks.v[5](subscriber, cause);
					} else {
						subscriber[1]();
					}
					$aA = undefined;
				}
				$aA;
			}
			$az = undefined;
		}
		$av = $az;
	}
	return $av;
}
function batch(body, $aC) {
	const $aD = $aC;
	let $aE = null;
	if ($aD[0] === 0) {
		const current = $aD[1];
		$aE = body(current);
	} else {
		const fresh = new2();
		const result = body(fresh);
		drain(fresh);
		fresh[5].v = true;
		$aE = result;
	}
	return $aE;
}
function write_at(root2, at, lend, modify, value, $G) {
	const path = store_path_steps(at);
	const found = spine(root2, path);
	const need = !(is_empty(found[0])) || !(is_empty(found[1]));
	const node = __clone(found[2]);
	let lent = [ false, false, [ [  ], [  ] ] ];
	lend((place) => {
		lent[0] = true;
		lent[1] = store_diff(place, [ [ value ], 0 ], node, need, lent[2]);
		return;
	});
	if (!(lent[0])) {
		return false;
	}
	const changed = lent[1];
	let woken = __clone(lent[2]);
	if (changed) {
		touch_spine(found[1], woken);
	}
	for (const feed of woken[1]) {
		feed[2]();
	}
	modify((place) => {
		place[0][place[1]] = __clone(value);
		return;
	});
	for (const feed2 of woken[1]) {
		feed2[3]();
	}
	let $aq = null;
	if (changed) {
		for (const slot of found[0]) {
			woken[0].push(__clone(slot));
		}
		const $al = found[3];
		let $am = null;
		if ($al[0] === 0) {
			const log = $al[1];
			$am = record(log, [ path, [ 1 ] ]);
		} else {
			$am = undefined;
		}
		$aq = $am;
	}
	$aq;
	deliver(woken[0], $G);
	return true;
}
function patch(self, value, $F) {
	return write_at(self[0], self[1], self[2], self[3], value, $F);
}
function lent_option(lend) {
	let out = [ 1 ];
	lend((held) => {
		out = [ 0, __clone(held[0][held[1]]) ];
		return;
	});
	return out;
}
function get2(self) {
	return lent_option(self[2]);
}
const $aF = [ [ [ [ "partial-door.vl::App", 1, "scores", [ 0 ] ] ] ] ];
function maybe_key_path2(path, gate, key) {
	const parts = key[0][0];
	let at = path;
	let behind = gate;
	for (const step of parts) {
		const $aG = step[3];
		let $aH = null;
		if ($aG[0] === 0) {
			at = path_child(at, [ 0, step[1] ]);
			$aH = undefined;
		} else if ($aG[0] === 1) {
			const position = $aG[1];
			const width = $aG[2];
			const child = step[1] + 1;
			behind = flag_path(at, child);
			at = path_child(at, [ 0, child ]);
			if (width > 1) {
				at = path_child(at, [ 0, position ]);
			}
			$aH = undefined;
		} else if ($aG[0] === 3) {
			const hash3 = $aG[1];
			at = path_child(at, [ 1, __clone(hash3) ]);
			behind = flag_path(at, 1);
			at = path_child(at, [ 0, 1 ]);
			$aH = undefined;
		} else {
			$aH = (() => {
				throw __panic("a store handle cannot follow the list position in `" + name2(key) + "`: a position has no node of its own in a store (it shifts under a splice); read an element of a keyed list with `.by_key(key)`", "std/src/reactive/store_core.vl:1546:26");
			})();
		}
		$aH;
	}
	return [ at, behind ];
}
function reach2(self, key) {
	const $aI = maybe_key_path2(self[1], self[1], key);
	const path = $aI[0];
	const gate = $aI[1];
	const lend = self[2];
	const modify = self[3];
	return [ self[0], path, (f) => {
		return lend((held) => {
			__mkey_lend(held, key, f, 1);
			return;
		});
	}, (f) => {
		return modify((held) => {
			__mkey_lend(held, key, f, 1);
			return;
		});
	}, gate ];
}
function store_leaf_diff2(self, other, node, need, woken) {
	if (!(need) && is_none(node)) {
		return false;
	}
	const changed = self[0][self[1]] !== other[0][other[1]];
	if (changed) {
		store_wake_all(node, woken);
	}
	return changed;
}
function store_diff2(self, other, node, need, woken) {
	return store_leaf_diff2(self, other, node, need, woken);
}
function write_at2(root2, at, lend, modify, value, $G) {
	const path = store_path_steps(at);
	const found = spine(root2, path);
	const need = !(is_empty(found[0])) || !(is_empty(found[1]));
	const node = __clone(found[2]);
	let lent = [ false, false, [ [  ], [  ] ] ];
	lend((place) => {
		lent[0] = true;
		lent[1] = store_diff2(place, [ [ value ], 0 ], node, need, lent[2]);
		return;
	});
	if (!(lent[0])) {
		return false;
	}
	const changed = lent[1];
	let woken = __clone(lent[2]);
	if (changed) {
		touch_spine(found[1], woken);
	}
	for (const feed of woken[1]) {
		feed[2]();
	}
	modify((place) => {
		place[0][place[1]] = __clone(value);
		return;
	});
	for (const feed2 of woken[1]) {
		feed2[3]();
	}
	let $aL = null;
	if (changed) {
		for (const slot of found[0]) {
			woken[0].push(__clone(slot));
		}
		const $aJ = found[3];
		let $aK = null;
		if ($aJ[0] === 0) {
			const log = $aJ[1];
			$aK = record(log, [ path, [ 1 ] ]);
		} else {
			$aK = undefined;
		}
		$aL = $aK;
	}
	$aL;
	deliver(woken[0], $G);
	return true;
}
function patch2(self, value, $F) {
	return write_at2(self[0], self[1], self[2], self[3], value, $F);
}
const draining_turns = __shared_new([  ]);
const tracing = __shared_new(false);
const trace_hooks = __shared_new([ (_identity, _site) => {
	return;
}, (_site) => {
	return;
}, (_identity) => {
	return "";
}, (_turn, _id) => {
	return;
}, (_turn, _subscriber) => {
	return;
}, (_subscriber, _cause) => {
	return;
}, (_subscriber, _draining) => {
	return false;
}, (_turn, _id) => {
	return;
}, (_id, _site) => {
	return;
} ]);
const waking = __shared_new([ 1 ]);
let scores = new3();
insert(scores, "ada", 3);
const root = [ __shared_new([ [ 0, "al" ], [ 1, 1.0, 2.0 ], [ 0, [ 0, 4 ] ], scores ]) ];
assert(eq3(get(maybe(root, $a)), [ 0, "al" ]), "an option\'s payload", "partial-door.vl:79:2");
assert(eq3(get(maybe(root, $h)), [ 0, 2.0 ]), "one slot of a payload", "partial-door.vl:80:2");
assert(eq3(get(maybe(root, $i)), [ 1 ]), "a variant that is not live", "partial-door.vl:81:2");
assert(put(maybe(root, $j), 5), "a nested option", "partial-door.vl:82:2");
assert(eq3(get(maybe(root, [ [ [ $k[0][0][0], [ "", 0, "", [ 3, hash("ada") ] ] ] ] ])), [ 0, 3 ]), "a map\'s entry", "partial-door.vl:83:2");
assert(!(put(maybe(root, [ [ [ $k[0][0][0], [ "", 0, "", [ 3, hash("bob") ] ] ] ] ]), 1)), "an absent entry is never made", "partial-door.vl:84:2");
assert(eq4(maybe(root, $a)[1], maybe(root, $a)[1]), "one key", "partial-door.vl:85:2");
const app = new4([ [ 0, [ "ann" ] ], new3() ]);
assert(eq3(identity(reach(app, $l)), identity(some(field(app, $z)))), "the store\'s one node", "partial-door.vl:87:2");
assert(patch(field2(reach(app, $l), $E), "bo", [ 1 ]), "a write through the step", "partial-door.vl:88:2");
assert(eq3(get2(field2(some(field(app, $z)), $E)), [ 0, "bo" ]), "read the old way", "partial-door.vl:89:2");
assert(!(patch2(reach2(app, [ [ [ $aF[0][0][0], [ "", 0, "", [ 3, hash("ada") ] ] ] ] ]), 1, [ 1 ])), "an absent entry is never made in a store", "partial-door.vl:90:2");
console.log("partial door ok");
//# sourceMappingURL=partial-door.mjs.map
