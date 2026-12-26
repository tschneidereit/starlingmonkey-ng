// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Integration tests for `crypto.subtle` that WPT doesn't cover: the derivation of HMAC keys, AES
//! with parameters and in situations that WPT's vectors don't include, and public and private keys
//! with the signatures, ciphertexts and shared secrets that Node.js computed for them.

// This file contains nothing platform-specific, so skip it on wasm32.
#![cfg(not(target_arch = "wasm32"))]

use core_runtime::runtime;
use core_runtime::test_util::eval_module_out_with_setup;

/// The keys and helpers of each test. `outcome` returns the name of the error that `promise` is
/// rejected with, or `fulfilled`.
const PRELUDE: &str = "const { subtle } = crypto;
    const bytes = (text) => Uint8Array.from(text, (c) => c.charCodeAt(0));
    const hex = (buffer) =>
        Array.from(new Uint8Array(buffer), (b) => b.toString(16).padStart(2, '0')).join('');
    const outcome = (promise) => promise.then(() => 'fulfilled', (error) => error.name);
    const importKey = (name) =>
        subtle.importKey('raw', bytes('pw'), name, false, ['deriveBits', 'deriveKey']);
    const aesKey = (name, usages) =>
        subtle.importKey('raw', bytes('0123456789abcdef'), name, true, usages);
    const pbkdf2 = { name: 'PBKDF2', salt: bytes('pw'), iterations: 1, hash: 'SHA-256' };
    const hkdf = { name: 'HKDF', salt: bytes('pw'), info: bytes('pw'), hash: 'SHA-256' };
    const cases = [[pbkdf2, await importKey('PBKDF2')], [hkdf, await importKey('HKDF')]];
    const hmac = { name: 'HMAC', hash: 'SHA-256' };
    globalThis.__out = [];";

fn run(code: &str) -> String {
    eval_module_out_with_setup(
        || runtime::register_global_initializer(web_globals::add_to_global),
        &format!("{PRELUDE}\n{code}"),
    )
}

#[test]
fn hmac_keys_are_derived() {
    // The expected keys were computed by Node.js.
    let keys = run("for (const [algorithm, key] of cases) {
            const type = { ...hmac, length: 256 };
            const derived = await subtle.deriveKey(algorithm, key, type, true, ['sign']);
            __out.push(hex(await subtle.exportKey('raw', derived)), derived.algorithm.length);
        }");
    assert_eq!(
        keys,
        "1fd3dca6060176ac7538f077de49796582a9d0b1ca87bb5b3d5035d5fc1a788d,256,\
         0b9308752fcdc713dff238cc598625dc6e876750a007178847148f8aac9d85be,256"
    );
}

#[test]
fn a_derived_hmac_key_has_the_block_size_by_default() {
    let lengths = run("for (const [algorithm, key] of cases) {
            for (const hash of ['SHA-1', 'SHA-384']) {
                const type = { name: 'HMAC', hash };
                const derived = await subtle.deriveKey(algorithm, key, type, true, ['sign']);
                __out.push(derived.algorithm.length);
            }
        }");
    assert_eq!(lengths, "512,1024,512,1024");
}

#[test]
fn derive_key_checks_the_derived_key_type() {
    let errors = run("for (const [algorithm, key] of cases) {
            const derive = (type, usages) =>
                outcome(subtle.deriveKey(algorithm, key, type, false, usages));
            __out.push(await derive({ ...hmac, length: 0 }, ['sign']));
            __out.push(await derive({ ...hmac, length: 9 }, ['sign']));
            __out.push(await derive('HKDF', ['deriveBits']));
            __out.push(await derive(hmac, []));
            __out.push(await derive(hmac, ['encrypt']));
        }");
    let expected = "TypeError,OperationError,OperationError,SyntaxError,SyntaxError";
    assert_eq!(errors, format!("{expected},{expected}"));
}

#[test]
fn keys_are_only_used_with_their_algorithm() {
    let errors = run(
        "const mac = await subtle.importKey('raw', bytes('pw'), hmac, true, ['sign']);
        const data = bytes('data');
        for (const [algorithm, key] of cases) {
            __out.push(key.algorithm.name, Object.keys(key.algorithm).length);
            __out.push(await outcome(subtle.deriveBits(algorithm, mac, 256)));
            __out.push(await outcome(subtle.sign('HMAC', key, data)));
            __out.push(await outcome(subtle.verify('HMAC', key, data, data)));
            __out.push(await outcome(subtle.exportKey('raw', key)));
        }",
    );
    let expected = "InvalidAccessError,InvalidAccessError,InvalidAccessError,NotSupportedError";
    assert_eq!(errors, format!("PBKDF2,1,{expected},HKDF,1,{expected}"));
}

#[test]
fn members_are_copied_in_the_order_of_their_dictionary() {
    // Reading the name of `hash` changes the salt. The specification copies the members in the
    // order in which each dictionary declares them.
    let same = run("for (const [algorithm, key] of cases) {
            const expected = hex(await subtle.deriveBits(algorithm, key, 256));
            const salt = bytes('pw');
            const hash = { get name() { salt.fill(0); return 'SHA-256'; } };
            const bits = await subtle.deriveBits({ ...algorithm, salt, hash }, key, 256);
            __out.push(hex(bits) === expected);
        }");
    assert_eq!(same, "true,false");
}

#[test]
fn a_length_that_hkdf_cannot_derive_is_rejected() {
    let outcomes = run("const [algorithm, key] = cases[1];
        for (const length of [255 * 256, 255 * 256 + 8, 2 ** 32 - 8]) {
            __out.push(await outcome(subtle.deriveBits(algorithm, key, length)));
        }");
    assert_eq!(outcomes, "fulfilled,OperationError,OperationError");
}

#[test]
fn the_ctr_counter_wraps_around_within_its_length() {
    // The expected ciphertexts were computed by Node.js.
    let ciphertexts = run("const key = await aesKey('AES-CTR', ['encrypt']);
        for (const length of [1, 7, 8, 9, 64, 128]) {
            const algorithm = { name: 'AES-CTR', counter: new Uint8Array(16).fill(255), length };
            __out.push(hex(await subtle.encrypt(algorithm, key, new Uint8Array(20))).slice(32));
        }");
    assert_eq!(
        ciphertexts,
        "844a25f4,f68b68d7,52f2ec61,5a7b934b,d0d5682c,0b9b15da"
    );
}

#[test]
fn ctr_rejects_data_that_reuses_a_counter_block() {
    let outcomes = run(
        "const key = await aesKey('AES-CTR', ['encrypt', 'decrypt']);
        for (const [length, size] of [[1, 32], [1, 33], [3, 128], [3, 129], [0, 0], [129, 0]]) {
            const algorithm = { name: 'AES-CTR', counter: new Uint8Array(16).fill(5), length };
            const data = new Uint8Array(size);
            __out.push(await outcome(subtle.encrypt(algorithm, key, data)));
            __out.push(await outcome(subtle.decrypt(algorithm, key, data)));
        }",
    );
    let (ok, error) = ("fulfilled,fulfilled", "OperationError,OperationError");
    let expected = [ok, error, ok, error, error, error].join(",");
    assert_eq!(outcomes, expected);
}

#[test]
fn gcm_supports_other_iv_lengths() {
    // The expected ciphertexts were computed by Node.js.
    let results = run(
        "const key = await aesKey('AES-GCM', ['encrypt', 'decrypt']);
        const message = bytes('a message of 23 bytes..');
        const additionalData = bytes('additional data');
        for (const [size, tagLength] of [[12, 96], [16, 104], [17, 120], [60, 112], [128, 128]]) {
            const iv = new Uint8Array(size).fill(7);
            const algorithm = { name: 'AES-GCM', iv, additionalData, tagLength };
            const ciphertext = await subtle.encrypt(algorithm, key, message);
            const plaintext = await subtle.decrypt(algorithm, key, ciphertext);
            __out.push(hex(ciphertext), hex(plaintext) === hex(message));
        }",
    );
    let expected = [
        "9aa764700600fb6e3185a962b3d18082b67aba00151be08b78915071d3150f1d072af6",
        "79b948bbd4756686bc94b226e31c3b5fc508bd92b25251cafbe8fdb7e715beb5b929bcdb",
        "900ae75c09ab8c3e0f165b2db505feb9db89e6046cd569bbae17dc2409248fd7fe35b8e7847d",
        "c861dfd3b831274449986e36c47377371ac4fb8f6888b789d2f62c1affd655564ce0ea02f1",
        "170aa570ff53a4c1ed60cb67fc0c693bed932b1957e598526f6c534dc21ea00328e52054914ec4",
    ];
    let expected: Vec<String> = expected.iter().map(|text| format!("{text},true")).collect();
    assert_eq!(results, expected.join(","));
}

#[test]
fn every_failure_to_decrypt_has_the_same_error() {
    let errors = run("const errors = new Set();
        const failure = async (algorithm, key, data) => {
            const error = await subtle.decrypt(algorithm, key, data).catch((error) => error);
            errors.add(`${error.name}: ${error.message}`);
        };
        const cbc = { name: 'AES-CBC', iv: new Uint8Array(16) };
        const cbcKey = await aesKey('AES-CBC', ['encrypt', 'decrypt']);
        await failure(cbc, cbcKey, new Uint8Array(0));
        await failure(cbc, cbcKey, new Uint8Array(15));
        // The padding of this ciphertext is invalid.
        const ciphertext = new Uint8Array(await subtle.encrypt(cbc, cbcKey, new Uint8Array(32)));
        await failure(cbc, cbcKey, ciphertext.subarray(0, 32));
        const gcm = { name: 'AES-GCM', iv: new Uint8Array(12) };
        const gcmKey = await aesKey('AES-GCM', ['encrypt', 'decrypt']);
        await failure(gcm, gcmKey, new Uint8Array(15));
        await failure(gcm, gcmKey, new Uint8Array(16));
        await failure({ ...gcm, tagLength: 32 }, gcmKey, new Uint8Array(20));
        __out.push(...errors);");
    assert_eq!(errors, "OperationError: Cipher job failed");
}

#[test]
fn aes_kw_wraps_a_json_web_key_of_any_length() {
    let results = run("const algorithm = 'AES-KW';
        const wrappingKey = await aesKey(algorithm, ['wrapKey', 'unwrapKey']);
        for (let size = 1; size <= 8; size++) {
            const key = await subtle.importKey('raw', new Uint8Array(size), hmac, true, ['sign']);
            const wrapped = await subtle.wrapKey('jwk', key, wrappingKey, algorithm);
            const unwrapped = await subtle.unwrapKey(
                'jwk', wrapped, wrappingKey, algorithm, hmac, true, ['sign']);
            __out.push(wrapped.byteLength % 8, unwrapped.algorithm.length);
        }
        const short = await subtle.importKey('raw', new Uint8Array(8), hmac, true, ['sign']);
        __out.push(await outcome(subtle.wrapKey('raw', short, wrappingKey, algorithm)));");
    assert_eq!(
        results,
        "0,8,0,16,0,24,0,32,0,40,0,48,0,56,0,64,OperationError"
    );
}

#[test]
fn wrapped_json_web_keys_do_not_depend_on_changes_of_object_prototype() {
    let results = run(
        "const algorithm = { name: 'AES-GCM', iv: new Uint8Array(12) };
        const usages = ['encrypt', 'decrypt', 'wrapKey', 'unwrapKey'];
        const wrappingKey = await aesKey('AES-GCM', usages);
        const key = await aesKey('AES-CBC', ['encrypt']);
        let calls = 0;
        Object.prototype.toJSON = () => { calls++; return {}; };
        const wrapped = await subtle.wrapKey('jwk', key, wrappingKey, algorithm);
        delete Object.prototype.toJSON;
        const json = await subtle.decrypt(algorithm, wrappingKey, wrapped);
        __out.push(calls, String.fromCharCode(...new Uint8Array(json)));
        const unwrap = async (text) => {
            const wrapped = await subtle.encrypt(algorithm, wrappingKey, bytes(text));
            return outcome(subtle.unwrapKey(
                'jwk', wrapped, wrappingKey, algorithm, 'AES-CBC', true, ['encrypt']));
        };
        const k = 'AAAAAAAAAAAAAAAAAAAAAA';
        Object.prototype.kty = 'oct';
        Object.prototype.k = k;
        __out.push(await unwrap(JSON.stringify({ k })));
        __out.push(await unwrap(JSON.stringify({ kty: 'oct' })));
        __out.push(await unwrap('{'), await unwrap('1'), await unwrap('null'));
        __out.push(await unwrap(JSON.stringify({ kty: 'oct', k })));",
    );
    assert_eq!(
        results,
        "0,{\"key_ops\":[\"encrypt\"],\"ext\":true,\"alg\":\"A128CBC\",\
         \"kty\":\"oct\",\"k\":\"MDEyMzQ1Njc4OWFiY2RlZg\"},\
         DataError,DataError,DataError,DataError,DataError,fulfilled"
    );
}

#[test]
fn aes_keys_are_only_used_for_their_usages() {
    let errors = run("const gcm = { name: 'AES-GCM', iv: new Uint8Array(12) };
        const cbc = { name: 'AES-CBC', iv: new Uint8Array(16) };
        const key = await aesKey('AES-GCM', ['encrypt']);
        const kw = await aesKey('AES-KW', ['wrapKey']);
        const secret = await subtle.importKey('raw', bytes('pw'), 'HKDF', false, ['deriveBits']);
        const hidden = await subtle.generateKey(
            { name: 'AES-CBC', length: 128 }, false, ['encrypt']);
        const data = new Uint8Array(16);
        __out.push(await outcome(subtle.encrypt(cbc, key, data)));
        __out.push(await outcome(subtle.decrypt(gcm, key, data)));
        __out.push(await outcome(subtle.encrypt('AES-KW', kw, data)));
        __out.push(await outcome(subtle.wrapKey('raw', key, key, gcm)));
        __out.push(await outcome(subtle.wrapKey('raw', secret, kw, 'AES-KW')));
        __out.push(await outcome(subtle.wrapKey('raw', hidden, kw, 'AES-KW')));
        __out.push(await outcome(subtle.wrapKey('raw', key, kw, 'HMAC')));
        __out.push(await outcome(subtle.wrapKey('spki', key, kw, 'AES-KW')));
        __out.push(await outcome(aesKey('AES-KW', ['encrypt'])));");
    assert_eq!(
        errors,
        "InvalidAccessError,InvalidAccessError,NotSupportedError,InvalidAccessError,\
         NotSupportedError,InvalidAccessError,NotSupportedError,NotSupportedError,SyntaxError"
    );
}

/// Run `code` after [`PRELUDE`] with `vectors`, the keys and results from Node.js, and helpers for
/// them. `importDer` imports a key in the format `spki` or `pkcs8`.
fn run_with_vectors(code: &str) -> String {
    let vectors = include_str!("fixtures/asymmetric_keys.js");
    run(&format!(
        "{vectors}
        const decode = (text) =>
            bytes(atob(text.replaceAll('-', '+').replaceAll('_', '/')));
        const importDer = (format, key, algorithm, usages) =>
            subtle.importKey(format, decode(key), algorithm, true, usages);
        const message = bytes('message');
        const {{ p256, p384, p521, ed25519, x25519 }} = vectors;
        const pss = {{ name: 'RSA-PSS', saltLength: 32 }};
        const rsa = (name) => ({{ name, hash: 'SHA-256' }});
        // The name, the parameters for signing, the parameters for importing, and the vectors.
        const signatures = [
            ['RSASSA-PKCS1-v1_5', rsa('RSASSA-PKCS1-v1_5'),
                {{ pkcs8: vectors.rsaPkcs8, spki: vectors.rsaSpki, signature: vectors.rs256 }}],
            [pss, rsa('RSA-PSS'),
                {{ pkcs8: vectors.rsaPkcs8, spki: vectors.rsaSpki, signature: vectors.ps256 }}],
            ...[p256, p384, p521].map((vector) =>
                [{{ name: 'ECDSA', hash: vector.hash }},
                    {{ name: 'ECDSA', namedCurve: vector.curve }}, vector]),
            ['Ed25519', 'Ed25519', ed25519],
        ];
        {code}"
    ))
}

#[test]
fn signatures_made_by_node_are_verified() {
    let results = run_with_vectors(
        "for (const [algorithm, type, vector] of signatures) {
            const key = await importDer('spki', vector.spki, type, ['verify']);
            const signature = decode(vector.signature);
            const results = [await subtle.verify(algorithm, key, signature, message)];
            results.push(await subtle.verify(algorithm, key, signature, bytes('Message')));
            // Every changed byte, a missing byte and an additional byte make a signature invalid.
            let accepted = 0;
            for (let i = 0; i < signature.length; i += 7) {
                const changed = signature.slice();
                changed[i] ^= 1;
                accepted += await subtle.verify(algorithm, key, changed, message);
            }
            const longer = new Uint8Array(signature.length + 1);
            longer.set(signature);
            for (const other of [signature.subarray(1), longer, new Uint8Array()]) {
                accepted += await subtle.verify(algorithm, key, other, message);
            }
            const zeros = new Uint8Array(signature.length);
            accepted += await subtle.verify(algorithm, key, zeros, message);
            __out.push(`${results}:${accepted}`);
        }",
    );
    assert_eq!(results, ["true,false:0"; 6].join(","));
}

#[test]
fn private_keys_from_node_sign_like_node() {
    let results = run_with_vectors(
        "for (const [algorithm, type, vector] of signatures) {
            const key = await importDer('pkcs8', vector.pkcs8, type, ['sign']);
            const publicKey = await importDer('spki', vector.spki, type, ['verify']);
            const signature = await subtle.sign(algorithm, key, message);
            const verified = await subtle.verify(algorithm, publicKey, signature, message);
            __out.push(`${verified}:${hex(signature) === hex(decode(vector.signature))}`);
        }",
    );
    // RSASSA-PKCS1-v1_5 and Ed25519 are deterministic, the other signatures contain random data.
    assert_eq!(
        results,
        "true:true,true:false,true:false,true:false,true:false,true:true"
    );
}

#[test]
fn exported_keys_have_the_same_encoding_as_in_node() {
    let results = run_with_vectors(
        "for (const [, type, vector] of signatures) {
            for (const [format, usages] of [['pkcs8', ['sign']], ['spki', ['verify']]]) {
                const key = await importDer(format, vector[format], type, usages);
                const same = (buffer) => hex(buffer) === hex(decode(vector[format]));
                const jwk = await subtle.exportKey('jwk', key);
                const copy = await subtle.importKey('jwk', jwk, type, true, usages);
                __out.push(same(await subtle.exportKey(format, key))
                    && same(await subtle.exportKey(format, copy)));
            }
        }",
    );
    assert_eq!(results, ["true"; 12].join(","));
}

#[test]
fn an_oaep_ciphertext_made_by_node_is_decrypted() {
    let results = run_with_vectors(
        "const type = rsa('RSA-OAEP');
        const key = await importDer('pkcs8', vectors.rsaPkcs8, type, ['decrypt']);
        const ciphertext = decode(vectors.oaep);
        const label = bytes('label');
        const algorithm = { name: 'RSA-OAEP', label };
        __out.push(hex(await subtle.decrypt(algorithm, key, ciphertext)) === hex(message));
        __out.push(await outcome(subtle.decrypt('RSA-OAEP', key, ciphertext)));
        ciphertext[100] ^= 1;
        __out.push(await outcome(subtle.decrypt(algorithm, key, ciphertext)));
        const publicKey = await importDer('spki', vectors.rsaSpki, type, ['encrypt']);
        // 190 is the maximum for a modulus of 256 bytes and a digest of 32 bytes.
        for (const size of [0, 190, 191]) {
            const data = new Uint8Array(size).fill(7);
            const encrypted = subtle.encrypt(algorithm, publicKey, data);
            __out.push(await outcome(encrypted.then(async (encrypted) => {
                const decrypted = await subtle.decrypt(algorithm, key, encrypted);
                if (hex(decrypted) !== hex(data)) throw new Error();
            })));
        }",
    );
    assert_eq!(
        results,
        "true,OperationError,OperationError,fulfilled,fulfilled,OperationError"
    );
}

#[test]
fn shared_secrets_are_the_same_as_in_node() {
    let results = run_with_vectors(
        "for (const vector of [p256, p384, p521, x25519]) {
            const type = vector.curve
                ? { name: 'ECDH', namedCurve: vector.curve } : { name: 'X25519' };
            const key = await importDer('pkcs8', vector.pkcs8, type, ['deriveBits', 'deriveKey']);
            const algorithm = { ...type, public: await importDer('spki', vector.peer, type, []) };
            const secret = hex(decode(vector.secret));
            __out.push(hex(await subtle.deriveBits(algorithm, key, null)) === secret);
            __out.push(hex(await subtle.deriveBits(algorithm, key, 128)) === secret.slice(0, 32));
            const aes = { name: 'AES-GCM', length: 256 };
            const derived = await subtle.deriveKey(algorithm, key, aes, true, ['encrypt']);
            __out.push(hex(await subtle.exportKey('raw', derived)) === secret.slice(0, 64));
        }",
    );
    assert_eq!(results, ["true"; 12].join(","));
}

#[test]
fn malformed_der_is_rejected() {
    let results = run_with_vectors(
        "const keys = [
            ['spki', vectors.rsaSpki, rsa('RSA-PSS'), []],
            ['pkcs8', vectors.rsaPkcs8, rsa('RSA-PSS'), ['sign']],
        ];
        for (const vector of [p256, p521]) {
            const type = { name: 'ECDSA', namedCurve: vector.curve };
            keys.push(['spki', vector.spki, type, []], ['pkcs8', vector.pkcs8, type, ['sign']]);
        }
        keys.push(['spki', ed25519.spki, 'Ed25519', []]);
        keys.push(['pkcs8', ed25519.pkcs8, 'Ed25519', ['sign']]);
        for (const [format, key, type, usages] of keys) {
            const der = decode(key);
            const step = Math.ceil(der.length / 60);
            const outcomes = new Set();
            const add = async (set, bytes) =>
                set.add(await outcome(subtle.importKey(format, bytes, type, true, usages)));
            for (let i = 0; i < der.length; i += step) await add(outcomes, der.subarray(0, i));
            const longer = new Uint8Array(der.length + 1);
            longer.set(der);
            await add(outcomes, longer);
            __out.push([...outcomes].join('+'));
            // Some changed bytes result in another valid key.
            const changed = new Set(['DataError', 'fulfilled']);
            for (let i = 0; i < der.length; i += step) {
                for (const mask of [1, 0x80, 0xff]) {
                    const copy = der.slice();
                    copy[i] ^= mask;
                    await add(changed, copy);
                }
            }
            __out.push([...changed].join('+'));
        }",
    );
    assert_eq!(results, ["DataError,DataError+fulfilled"; 8].join(","));
}

#[test]
fn private_json_web_keys_with_inconsistent_members_are_rejected() {
    let outcomes = run_with_vectors(
        "const ecdsa = { name: 'ECDSA', namedCurve: 'P-256' };
        const keys = [
            [rsa('RSA-PSS'), vectors.rsaPkcs8, ['n', 'e', 'd', 'p', 'q', 'dp', 'dq', 'qi']],
            [ecdsa, p256.pkcs8, ['x', 'y', 'd']],
            ['Ed25519', ed25519.pkcs8, ['x', 'd']],
        ];
        for (const [type, pkcs8, members] of keys) {
            const jwk = await subtle.exportKey('jwk', await importDer('pkcs8', pkcs8, type, ['sign']));
            const importJwk = (changes) =>
                outcome(subtle.importKey('jwk', { ...jwk, ...changes }, type, true, ['sign']));
            const outcomes = new Set();
            for (const name of members) {
                const last = jwk[name].at(-5) === 'A' ? 'B' : 'A';
                const changed = jwk[name].slice(0, -5) + last + jwk[name].slice(-4);
                outcomes.add(await importJwk({ [name]: changed }));
                outcomes.add(await importJwk({ [name]: '' }));
                outcomes.add(await importJwk({ [name]: jwk[name] + '=' }));
            }
            outcomes.add(await importJwk({ kty: 'oct' }));
            outcomes.add(await importJwk({ alg: 'none' }));
            outcomes.add(await importJwk({ use: 'enc' }));
            outcomes.add(await importJwk({ key_ops: ['verify'] }));
            __out.push(await importJwk({}), [...outcomes].join('+'));
        }
        const jwk = await subtle.exportKey('jwk',
            await importDer('pkcs8', vectors.rsaPkcs8, rsa('RSA-PSS'), ['sign']));
        for (const changes of [{ oth: [{}] }, { p: undefined }]) {
            const changed = { ...jwk, ...changes };
            __out.push(await outcome(
                subtle.importKey('jwk', changed, rsa('RSA-PSS'), true, ['sign'])));
        }",
    );
    let pair = "fulfilled,DataError";
    assert_eq!(
        outcomes,
        format!("{pair},{pair},{pair},DataError,DataError")
    );
}

#[test]
fn a_key_pair_has_the_usages_and_parameters_of_its_generation() {
    let results = run(
        "const exponent = new Uint8Array([0, 1, 0, 1]);
        const { publicKey, privateKey } = await subtle.generateKey({
            name: 'rsa-pss', modulusLength: 1024, publicExponent: exponent, hash: 'sha-384',
        }, false, ['verify', 'sign']);
        for (const key of [publicKey, privateKey]) {
            const { name, modulusLength, publicExponent, hash } = key.algorithm;
            __out.push(key.type, key.extractable, key.usages, name, modulusLength,
                hex(publicExponent), hash.name);
        }
        const signature = await subtle.sign({ name: 'RSA-PSS', saltLength: 3 }, privateKey, exponent);
        for (const saltLength of [3, 4]) {
            const algorithm = { name: 'RSA-PSS', saltLength };
            __out.push(await subtle.verify(algorithm, publicKey, signature, exponent));
        }",
    );
    assert_eq!(
        results,
        "public,true,verify,RSA-PSS,1024,00010001,SHA-384,\
         private,false,sign,RSA-PSS,1024,00010001,SHA-384,true,false"
    );
}

#[test]
fn rsa_generation_checks_its_parameters() {
    let outcomes = run(
        "const generate = (modulusLength, publicExponent) => outcome(subtle.generateKey(
            { name: 'RSA-PSS', modulusLength, publicExponent, hash: 'SHA-256' }, true, ['sign']));
        for (const exponent of [[], [1], [2], [0, 0], [1, 0, 0, 0, 1], [3]]) {
            __out.push(await generate(1024, new Uint8Array(exponent)));
        }
        for (const length of [0, 256, 16385, 2 ** 32 - 1, 2 ** 32]) {
            __out.push(await generate(length, new Uint8Array([1, 0, 1])));
        }
        __out.push(await generate(1024, [1, 0, 1]));
        __out.push(await generate(1024, new Uint16Array([3])));",
    );
    let failed = "OperationError,OperationError,OperationError,OperationError";
    assert_eq!(
        outcomes,
        format!("{failed},OperationError,fulfilled,{failed},TypeError,TypeError,TypeError")
    );
}

#[test]
fn keys_are_only_agreed_on_between_keys_of_the_same_kind() {
    let outcomes = run_with_vectors(
        "const ecdh = (vector) => ({ name: 'ECDH', namedCurve: vector.curve });
        const key = await importDer('pkcs8', p256.pkcs8, ecdh(p256), ['deriveBits']);
        const peer = await importDer('spki', p256.peer, ecdh(p256), []);
        const publics = [
            peer,
            key,
            await importDer('spki', p384.peer, ecdh(p384), []),
            await importDer('spki', x25519.peer, 'X25519', []),
            await importDer('spki', p256.peer, { name: 'ECDSA', namedCurve: 'P-256' }, []),
        ];
        for (const name of ['ECDH', 'X25519']) {
            for (const other of publics) {
                __out.push(await outcome(subtle.deriveBits({ name, public: other }, key, 256)));
            }
        }
        for (const length of [256, 257, 2 ** 32 - 1]) {
            __out.push(await outcome(subtle.deriveBits({ name: 'ECDH', public: peer }, key, length)));
        }
        const zeros = await subtle.importKey('raw', new Uint8Array(32), 'X25519', true, []);
        const own = await importDer('pkcs8', x25519.pkcs8, 'X25519', ['deriveBits']);
        __out.push(await outcome(subtle.deriveBits({ name: 'X25519', public: zeros }, own, 256)));",
    );
    let invalid = ["InvalidAccessError"; 9].join(",");
    assert_eq!(
        outcomes,
        format!("fulfilled,{invalid},fulfilled,OperationError,OperationError,OperationError")
    );
}

#[test]
fn private_keys_are_wrapped_in_every_format() {
    let results = run_with_vectors(
        "const wrapping = await aesKey('AES-GCM', ['wrapKey', 'unwrapKey']);
        const algorithm = { name: 'AES-GCM', iv: new Uint8Array(12) };
        for (const [, type, vector] of signatures) {
            const key = await importDer('pkcs8', vector.pkcs8, type, ['sign']);
            for (const format of ['pkcs8', 'jwk']) {
                const wrapped = await subtle.wrapKey(format, key, wrapping, algorithm);
                const unwrapped = await subtle.unwrapKey(
                    format, wrapped, wrapping, algorithm, type, true, ['sign']);
                const exported = hex(await subtle.exportKey('pkcs8', unwrapped));
                __out.push(exported === hex(decode(vector.pkcs8)));
            }
        }",
    );
    assert_eq!(results, ["true"; 12].join(","));
}
