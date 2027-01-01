// Callbacks, including promise executors, run on ordinary interruptible VM frames.
function Promise(executor) {
    if (typeof executor !== 'function') throw new TypeError('Expected a promise executor');
    const {promise, resolve, reject} = Promise.withResolvers();
    try { executor(resolve, reject); } catch (error) { reject(error); }
    return promise;
}

function Promise_finally(callback) {
    if (typeof callback !== 'function') return this.then();
    return this.then(
        value => Promise.resolve(callback()).then(() => value),
        error => Promise.resolve(callback()).then(() => { throw error; }),
    );
}

function Promise_race(values) {
    return new Promise((resolve, reject) => {
        for (const value of values) Promise.resolve(value).then(resolve, reject);
    });
}

function Promise_all(values) {
    return new Promise((resolve, reject) => {
        const results = [];
        let remaining = 1;
        for (const value of values) {
            const index = results.push(undefined) - 1;
            remaining++;
            Promise.resolve(value).then(v => {
                results[index] = v;
                if (--remaining === 0) resolve(results);
            }, reject);
        }
        if (--remaining === 0) resolve(results);
    });
}

function Promise_allSettled(values) {
    return new Promise(resolve => {
        const results = [];
        let remaining = 1;
        for (const value of values) {
            const index = results.push(undefined) - 1;
            remaining++;
            const settle = entry => {
                results[index] = entry;
                if (--remaining === 0) resolve(results);
            };
            Promise.resolve(value).then(
                value => settle({status: 'fulfilled', value}),
                reason => settle({status: 'rejected', reason}),
            );
        }
        if (--remaining === 0) resolve(results);
    });
}

function Promise_any(values) {
    return new Promise((resolve, reject) => {
        const errors = [];
        let remaining = 1;
        const failed = () => {
            if (--remaining !== 0) return;
            const error = new Error('All promises were rejected');
            error.name = 'AggregateError';
            error.errors = errors;
            reject(error);
        };
        for (const value of values) {
            const index = errors.push(undefined) - 1;
            remaining++;
            Promise.resolve(value).then(resolve, reason => {
                errors[index] = reason;
                failed();
            });
        }
        failed();
    });
}

function Array_from(values, map, receiver) {
    const result = [];
    if (values != null && typeof values === 'object' && !Array.isArray(values) &&
        !(values instanceof Map) && !(values instanceof Set)) {
        const length = Math.floor(Number(values.length));
        for (let i = 0; i < length; i++) result.push(values[i]);
    } else result.push(...values);
    if (map === undefined) return result;
    for (let i = 0; i < result.length; i++) result[i] = map.call(receiver, result[i], i);
    return result;
}

function Array_map(fn, receiver) {
    const output = [], length = this.length;
    for (let i = 0; i < length; i++) output.push(fn.call(receiver, this[i], i, this));
    return output;
}
function Array_forEach(fn, receiver) {
    const length = this.length;
    for (let i = 0; i < length; i++) fn.call(receiver, this[i], i, this);
}
function Array_filter(fn, receiver) {
    const output = [], length = this.length;
    for (let i = 0; i < length; i++) {
        const value = this[i];
        if (fn.call(receiver, value, i, this)) output.push(value);
    }
    return output;
}
function Array_flatMap(fn, receiver) { return this.map(fn, receiver).flat(); }
function Array_flat(depth = 1) {
    const result = [];
    function collect(values, n) {
        for (const item of values) {
            if (n > 0 && Array.isArray(item)) collect(item, n - 1);
            else result.push(item);
        }
    }
    collect(this, Math.floor(depth));
    return result;
}
function Array_some(fn, receiver) {
    const length = this.length;
    for (let i = 0; i < length; i++) if (fn.call(receiver, this[i], i, this)) return true;
    return false;
}
function Array_every(fn, receiver) {
    const length = this.length;
    for (let i = 0; i < length; i++) if (!fn.call(receiver, this[i], i, this)) return false;
    return true;
}
function Array_findIndex(fn, receiver) {
    const length = this.length;
    for (let i = 0; i < length; i++) if (fn.call(receiver, this[i], i, this)) return i;
    return -1;
}
function Array_find(fn, receiver) {
    const length = this.length;
    for (let i = 0; i < length; i++) {
        const item = this[i];
        if (fn.call(receiver, item, i, this)) return item;
    }
}
function Array_findLastIndex(fn, receiver) {
    for (let i = this.length - 1; i >= 0; i--) if (fn.call(receiver, this[i], i, this)) return i;
    return -1;
}
function Array_findLast(fn, receiver) {
    for (let i = this.length - 1; i >= 0; i--) {
        const item = this[i];
        if (fn.call(receiver, item, i, this)) return item;
    }
}
function Array_reduce(fn, ...initial) {
    const length = this.length;
    if (!length && !initial.length) throw new TypeError('Reduce of empty array with no initial value');
    let i = 0, value = initial.length ? initial[0] : this[i++];
    for (; i < length; i++) value = fn(value, this[i], i, this);
    return value;
}
function Array_reduceRight(fn, ...initial) {
    if (!this.length && !initial.length) throw new TypeError('Reduce of empty array with no initial value');
    let i = this.length - 1, value = initial.length ? initial[0] : this[i--];
    for (; i >= 0; i--) value = fn(value, this[i], i, this);
    return value;
}
function Array_sort(compare) {
    if (compare !== undefined && typeof compare !== 'function') throw new TypeError('Expected comparator');
    const after = (a, b) => {
        if (b === undefined) return false;
        if (a === undefined) return true;
        return compare === undefined ? String(a) > String(b) : compare(a, b) > 0;
    };
    const n = this.length;
    let src = this.slice(), dst = [];
    for (let width = 1; width < n; width *= 2) {
        for (let start = 0; start < n; start += 2 * width) {
            const middle = Math.min(start + width, n), end = Math.min(middle + width, n);
            let i = start, j = middle;
            for (let k = start; k < end; k++) {
                dst[k] = j < end && (i >= middle || after(src[i], src[j])) ? src[j++] : src[i++];
            }
        }
        const temp = src; src = dst; dst = temp;
    }
    for (let i = 0; i < n; i++) this[i] = src[i];
    return this;
}
function Array_toSorted(compare) { return this.slice().sort(compare); }
function Array_concat(...values) {
    const result = this.slice();
    for (const item of values) {
        if (Array.isArray(item)) result.push(...item);
        else result.push(item);
    }
    return result;
}
function Array_entries() { return this.map((v, i) => [i, v]); }
function Array_keys() { return this.map((v, i) => i); }
function Map_forEach(fn, receiver) { for (const [k,v] of this) fn.call(receiver, v, k, this); }
function Set_forEach(fn, receiver) { for (const v of this) fn.call(receiver, v, v, this); }
function Object_fromEntries(entries) {
    const result = {};
    for (const [key, value] of entries) result[key] = value;
    return result;
}
function Object_groupBy(values, fn) {
    let index = 0;
    const result = {};
    for (const value of values) {
        const key = fn(value, index++);
        if (!Object.hasOwn(result, key)) result[key] = [];
        result[key].push(value);
    }
    return result;
}
