// Capture intrinsics before user code can replace them. Encode JSON values
// without toJSON hooks, implicit conversions or forgiving stringify behavior.
(submit) => {
    const { freeze, getPrototypeOf, getOwnPropertyDescriptor, hasOwn } = Object;
    const objectPrototype = Object.prototype, arrayPrototype = Array.prototype;
    const ownKeys = Reflect.ownKeys, isArray = Array.isArray;
    const stringify = JSON.stringify, finite = Number.isFinite;
    const has = Function.call.bind(Set.prototype.has);
    const add = Function.call.bind(Set.prototype.add);
    const remove = Function.call.bind(Set.prototype.delete);
    const SetType = Set, ErrorType = TypeError;

    function encode(value, limit) {
        let output = '';
        const seen = new SetType();
        function emit(text) {
            if (text.length > limit - output.length) throw new ErrorType('JSON value is too large');
            output += text;
        }
        function property(value, key, depth) {
            const descriptor = getOwnPropertyDescriptor(value, key);
            if (!descriptor || !hasOwn(descriptor, 'value') || !descriptor.enumerable) unsupported();
            visit(descriptor.value, depth);
        }
        function unsupported() { throw new ErrorType('expected an acyclic JSON value'); }
        function visit(value, depth) {
            if (depth > 100) unsupported();
            if (value === null || typeof value === 'boolean' || typeof value === 'string'
                    || (typeof value === 'number' && finite(value))) {
                emit(stringify(value));
                return;
            }
            if (typeof value !== 'object' || has(seen, value)) unsupported();
            const array = isArray(value), proto = getPrototypeOf(value);
            if (array ? proto !== arrayPrototype : proto !== null && proto !== objectPrototype) unsupported();
            add(seen, value);
            const keys = ownKeys(value);
            if (array) {
                const len = getOwnPropertyDescriptor(value, 'length').value;
                if (keys.length !== len + 1) unsupported();
                emit('[');
                for (let i = 0; i < len; ++i) {
                    if (i) emit(',');
                    property(value, i, depth + 1);
                }
                emit(']');
            } else {
                emit('{');
                for (let i = 0; i < keys.length; ++i) {
                    const key = keys[i];
                    if (typeof key !== 'string') unsupported();
                    if (i) emit(',');
                    emit(stringify(key));
                    emit(':');
                    property(value, key, depth + 1);
                }
                emit('}');
            }
            remove(seen, value);
        }
        visit(value, 0);
        return output;
    }

    const tools = freeze({
        async search(query) {
            if (typeof query !== 'string') throw new ErrorType('search requires a string');
            return submit('search', query, '');
        },
        async schema(name) {
            if (typeof name !== 'string') throw new ErrorType('schema requires a name');
            return submit('schema', name, '');
        },
        async call(name, args) {
            if (typeof name !== 'string' || args === null || typeof args !== 'object' || isArray(args)) {
                throw new ErrorType('call requires a name and a JSON object');
            }
            return submit('call', name, encode(args, 65536));
        },
    });
    return [tools, value => value === undefined ? '' : typeof value === 'string' ? value : encode(value, 32768)];
}
