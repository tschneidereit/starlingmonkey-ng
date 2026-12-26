// The public and private keys of `node:crypto`, with keys, signatures, ciphertexts and shared
// secrets computed by Node.

import fs from "node:fs";
import crypto, {
  ECDH,
  KeyObject,
  Sign,
  Verify,
  createECDH,
  createHmac,
  createPrivateKey,
  createPublicKey,
  createSecretKey,
  createSign,
  createVerify,
  diffieHellman,
  generateKeyPair,
  generateKeyPairSync,
  getCurves,
  privateDecrypt,
  privateEncrypt,
  publicDecrypt,
  publicEncrypt,
  sign,
  verify,
} from "node:crypto";
import { promisify, types } from "node:util";
import { eq, deepEq, throws, once, within } from "./harness.mjs";
import vectors from "./crypto_key_vectors.mjs";

const { rsa, rsaPss, ed25519, x25519 } = vectors;
const curves = ["prime256v1", "secp384r1", "secp521r1", "secp256k1"];
const message = Buffer.from("message");
const passphrase = "secret";
const decode = (text) => Buffer.from(text, "base64");
/** The arguments with which `start` calls the callback that it receives. */
const callback = (start) =>
  within(new Promise((resolve) => start((...args) => resolve(args))), "the callback");
/** The `asymmetricKeyDetails` of `key`, with the exponent as a string. */
const details = (key) =>
  Object.fromEntries(Object.entries(key.asymmetricKeyDetails).map(([name, value]) =>
    [name, typeof value === "bigint" ? String(value) : value]));
const equal = (a, b, label) => eq(Buffer.compare(a, b), 0, label);

// Every encoding of a key results in the same key, and an exported key is encoded as Node does.
{
  const key = createPrivateKey(rsa.pkcs8);
  const publicKey = createPublicKey(rsa.spki);
  for (const pem of [rsa.pkcs1, `text before\n${rsa.pkcs1}text after`, rsa.pkcs8.replace(/\n/g, "\r\n")]) {
    eq(createPrivateKey(pem).equals(key), true, "private PEM");
  }
  for (const pem of [rsa.encryptedPkcs1, rsa.encryptedPkcs8]) {
    eq(createPrivateKey({ key: pem, passphrase }).equals(key), true, "encrypted PEM");
    throws(() => createPrivateKey(pem), "ERR_OSSL_CRYPTO_INTERRUPTED_OR_CANCELLED");
    throws(() => createPrivateKey({ key: pem, passphrase: "x".repeat(1025) }),
      "ERR_OSSL_CRYPTO_INTERRUPTED_OR_CANCELLED");
    throws(() => createPrivateKey({ key: pem, passphrase: "wrong" }), "ERR_OSSL_BAD_DECRYPT");
  }
  for (const input of [rsa.publicPkcs1, rsa.certificate, rsa.pkcs1, key]) {
    eq(createPublicKey(input).equals(publicKey), true, "public key");
  }
  eq(key.export({ format: "pem", type: "pkcs1" }), rsa.pkcs1);
  eq(key.export({ format: "pem", type: "pkcs8" }), rsa.pkcs8);
  eq(publicKey.export({ format: "pem", type: "spki" }), rsa.spki);
  eq(publicKey.export({ format: "pem", type: "pkcs1" }), rsa.publicPkcs1);
  for (const [exported, types] of [[key, ["pkcs1", "pkcs8"]], [publicKey, ["pkcs1", "spki"]]]) {
    const create = exported === key ? createPrivateKey : createPublicKey;
    for (const type of types) {
      const der = exported.export({ format: "der", type });
      eq(create({ key: der, format: "der", type }).equals(exported), true, `DER ${type}`);
      const longer = Buffer.concat([der, Buffer.from("more")]);
      eq(create({ key: longer, format: "der", type }).equals(exported), true, "bytes after DER");
      throws(() => create({ key: der.subarray(1), format: "der", type }));
      throws(() => create({ key: der.subarray(0, -1), format: "der", type }));
    }
    const jwk = exported.export({ format: "jwk" });
    eq(create({ key: jwk, format: "jwk" }).equals(exported), true, "JWK");
  }
  deepEq(details(key), { modulusLength: 2048, publicExponent: "65537" });
  deepEq([key.type, key.asymmetricKeyType, publicKey.type], ["private", "rsa", "public"]);
}
for (const curve of curves) {
  const { sec1, encryptedPkcs8, spki } = vectors[curve];
  const key = createPrivateKey(sec1);
  eq(key.export({ format: "pem", type: "sec1" }), sec1, `sec1 of ${curve}`);
  eq(createPublicKey(key).export({ format: "pem", type: "spki" }), spki, `spki of ${curve}`);
  eq(createPrivateKey({ key: encryptedPkcs8, passphrase }).equals(key), true);
  deepEq(details(key), { namedCurve: curve });
  const publicKey = createPublicKey(spki);
  for (const type of ["compressed", "uncompressed"]) {
    const raw = publicKey.export({ format: "raw-public", type });
    const input = { key: raw, format: "raw-public", asymmetricKeyType: "ec", namedCurve: curve };
    eq(createPublicKey(input).equals(publicKey), true, `raw ${type}`);
  }
}
for (const cipher of ["aes-128-cbc", "aes-192-cbc", "aes-256-cbc", "aes256"]) {
  for (const type of ["pkcs1", "pkcs8"]) {
    const pem = createPrivateKey(rsa.pkcs8).export({ format: "pem", type, cipher, passphrase });
    eq(createPrivateKey({ key: pem, passphrase }).export({ format: "pem", type: "pkcs8" }), rsa.pkcs8);
  }
}

// Malformed keys result in errors.
throws(() => createPublicKey("garbage"), "ERR_OSSL_UNSUPPORTED");
throws(() => createPrivateKey(rsa.spki), "ERR_OSSL_UNSUPPORTED");
throws(() => createPrivateKey(createPrivateKey(rsa.pkcs8)), "ERR_INVALID_ARG_TYPE");
throws(() => createPublicKey(createPublicKey(rsa.spki)), "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
for (const [pem, type] of [[rsa.pkcs8, "pkcs8"], [vectors.prime256v1.sec1, "sec1"]]) {
  const der = createPrivateKey(pem).export({ format: "der", type });
  for (let i = 0; i < der.length; i += Math.ceil(der.length / 40)) {
    throws(() => createPrivateKey({ key: der.subarray(0, i), format: "der", type }));
    const changed = Buffer.from(der);
    changed[i] ^= 0xff;
    try {
      const key = createPrivateKey({ key: changed, format: "der", type });
      eq(key.type, "private");
    } catch (error) {
      eq(error instanceof Error, true, "a changed byte");
    }
  }
}

// Signatures made by Node are verified, and changed ones aren't.
const checkSignature = (digest, key, signature) => {
  const publicKey = key.key ?? key;
  eq(verify(digest, message, key, signature), true, `signature for ${publicKey.asymmetricKeyType}`);
  eq(verify(digest, Buffer.from("Message"), key, signature), false);
  for (let i = 0; i < signature.length; i += 9) {
    const changed = Buffer.from(signature);
    changed[i] ^= 1;
    eq(verify(digest, message, key, changed), false, `changed byte ${i}`);
  }
  for (const other of [Buffer.alloc(0), signature.subarray(1), Buffer.alloc(signature.length)]) {
    eq(verify(digest, message, key, other), false, "malformed signature");
  }
};
const pss = { padding: crypto.constants.RSA_PKCS1_PSS_PADDING };
checkSignature("sha256", createPublicKey(rsa.spki), decode(rsa.pkcs1Signature));
checkSignature("sha512", { key: createPublicKey(rsa.spki), ...pss, saltLength: 20 }, decode(rsa.pssSignature));
checkSignature(undefined, createPublicKey(rsaPss.pkcs8), decode(rsaPss.signature));
checkSignature(null, createPublicKey(ed25519.spki), decode(ed25519.signature));
for (const curve of curves) {
  checkSignature("sha256", createPublicKey(vectors[curve].spki), decode(vectors[curve].signature));
}

// Signatures of the runtime have the encoding of Node, and the streams accept data in parts.
equal(sign("sha256", message, rsa.pkcs8), decode(rsa.pkcs1Signature));
equal(sign(null, message, ed25519.pkcs8), decode(ed25519.signature));
{
  const parts = createSign("RSA-SHA256");
  eq(parts instanceof Sign, true);
  parts.write("mess");
  parts.end("age");
  await once(parts, "finish");
  eq(parts.sign(rsa.pkcs8, "base64"), rsa.pkcs1Signature);
  throws(() => parts.sign(rsa.pkcs8), "ERR_CRYPTO_INVALID_STATE");
  const verifier = createVerify("sha256").update("6d657373616765", "hex");
  eq(verifier instanceof Verify, true);
  eq(verifier.verify(rsa.certificate, rsa.pkcs1Signature, "base64"), true);
}
for (const curve of curves) {
  const key = createPrivateKey(vectors[curve].sec1);
  const size = { prime256v1: 32, secp384r1: 48, secp521r1: 66, secp256k1: 32 }[curve];
  const options = { key, dsaEncoding: "ieee-p1363" };
  const signature = sign("sha384", message, options);
  eq(signature.length, 2 * size);
  eq(verify("sha384", message, options, signature), true);
  eq(verify("sha384", message, key, signature), false, "not DER");
  const der = createSign("sha384").update(message).sign(key);
  eq(der[0], 0x30);
  eq(createVerify("sha384").update(message).verify(key, der), true);
}
{
  const { privateKey, publicKey } = generateKeyPairSync("rsa-pss", {
    modulusLength: 1024, hashAlgorithm: "sha256", saltLength: 20,
  });
  const expected = { modulusLength: 1024, publicExponent: "65537", hashAlgorithm: "sha256",
    mgf1HashAlgorithm: "sha256", saltLength: 20 };
  deepEq(details(publicKey), expected);
  eq(verify("sha256", message, publicKey, sign("sha256", message, privateKey)), true);
  throws(() => sign("sha1", message, privateKey), "ERR_OSSL_DIGEST_NOT_ALLOWED");
  throws(() => sign("sha256", message, { key: privateKey, saltLength: 19 }), "ERR_OSSL_PSS_SALTLEN_TOO_SMALL");
  throws(() => privateKey.export({ format: "jwk" }), "ERR_CRYPTO_JWK_UNSUPPORTED_KEY_TYPE");
}
throws(() => sign("foo", message, rsa.pkcs8), "ERR_CRYPTO_INVALID_DIGEST");
throws(() => sign("sha256", message, ed25519.pkcs8), "ERR_OSSL_INVALID_DIGEST");
throws(() => sign("sha256", message, x25519.pkcs8), "ERR_OSSL_EVP_OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE");
throws(() => createSign("sha256").update(message).sign(ed25519.pkcs8), "ERR_CRYPTO_UNSUPPORTED_OPERATION");
throws(() => sign("sha256", message, undefined), "ERR_CRYPTO_SIGN_KEY_REQUIRED");
{
  const signature = decode(rsa.pkcs1Signature);
  const signed = await callback((done) => sign("sha256", message, rsa.pkcs8, done));
  eq(signed[0], null);
  equal(signed[1], signature);
  deepEq(await callback((done) => verify("sha256", message, rsa.spki, signature, done)), [null, true]);
}

// Encryption with RSA keys.
equal(privateDecrypt(rsa.pkcs8, decode(rsa.publicEncrypted)), message);
equal(privateDecrypt({ key: rsa.pkcs8, padding: 1 }, decode(rsa.publicEncryptedPkcs1)), message);
equal(privateEncrypt(rsa.pkcs8, message), decode(rsa.privateEncrypted));
equal(publicDecrypt(rsa.spki, decode(rsa.privateEncrypted)), message);
for (const oaepHash of ["sha1", "sha256", "sha512"]) {
  const options = { oaepHash, oaepLabel: "label" };
  const encrypted = publicEncrypt({ key: rsa.spki, ...options }, message);
  equal(privateDecrypt({ key: rsa.pkcs8, ...options }, encrypted), message);
  throws(() => privateDecrypt({ key: rsa.pkcs8, oaepHash }, encrypted), "ERR_OSSL_RSA_OAEP_DECODING_ERROR");
}
throws(() => publicEncrypt(rsa.spki, Buffer.alloc(215)), "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_KEY_SIZE");
// Invalid PKCS #1 v1.5 padding results in a message that depends on the ciphertext and the key.
{
  const invalid = Buffer.alloc(256, 1);
  const options = { key: rsa.pkcs8, padding: 1 };
  equal(privateDecrypt(options, invalid), privateDecrypt(options, invalid));
}

// Shared secrets.
for (const curve of curves) {
  const { sec1, other, secret } = vectors[curve];
  const publicKey = createPublicKey(other);
  equal(diffieHellman({ privateKey: createPrivateKey(sec1), publicKey }), decode(secret), curve);
  const ecdh = createECDH(curve);
  const { d } = createPrivateKey(sec1).export({ format: "jwk" });
  eq(ecdh.setPrivateKey(d, "base64url"), ecdh);
  const point = publicKey.export({ format: "raw-public" });
  for (const format of ["compressed", "uncompressed", "hybrid"]) {
    const converted = ECDH.convertKey(point, curve, undefined, undefined, format);
    eq(ecdh.computeSecret(converted, null, "base64"), secret, `${curve} ${format}`);
  }
  point[point.length - 1] ^= 1;
  throws(() => ecdh.computeSecret(point), "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY");
}
{
  const privateKey = createPrivateKey(x25519.pkcs8);
  equal(diffieHellman({ privateKey, publicKey: createPublicKey(x25519.other) }), decode(x25519.secret));
  throws(() => diffieHellman({ privateKey, publicKey: createPublicKey(vectors.prime256v1.spki) }),
    "ERR_CRYPTO_INCOMPATIBLE_KEY");
  const zeros = { key: Buffer.alloc(32), format: "raw-public", asymmetricKeyType: "x25519" };
  throws(() => diffieHellman({ privateKey, publicKey: createPublicKey(zeros) }), "ERR_OSSL_FAILED_DURING_DERIVATION");
  const [a, b] = [createECDH("secp256k1"), createECDH("secp256k1")];
  const [pointA, pointB] = [a.generateKeys("hex"), b.generateKeys("hex", "compressed")];
  eq(a.computeSecret(pointB, "hex", "hex"), b.computeSecret(pointA, "hex", "hex"));
}

// Keys that OpenSSL encrypted with triple DES.
{
  const key = createPrivateKey(fs.readFileSync(new URL("../../../../platform/tests/fixtures/tls/key.pem", import.meta.url)));
  const legacy = `-----BEGIN EC PRIVATE KEY-----
Proc-Type: 4,ENCRYPTED
DEK-Info: DES-EDE3-CBC,1C826C9443E7D6DC

Ye5xZ4VZGqFLNdGjeH2KsQ0UeEv/h5bIqiaPpnvUVpbcOkTbWI8CwDBhyeddMkrp
0O350aaQICjiCgI3Nx+aMfsExUoDpjopL8lFKeQNH9MB//AU6Pe6Dj4Hr3ciuihJ
mKj7OwSwxu/u5SorEtEBof6xgC8dYQ0CMygbFcQvTSY=
-----END EC PRIVATE KEY-----
`;
  const pkcs8 = `-----BEGIN ENCRYPTED PRIVATE KEY-----
MIHrMFYGCSqGSIb3DQEFDTBJMDEGCSqGSIb3DQEFDDAkBBBsZdArlM/A5OPB0xK7
ECeyAgIIADAMBggqhkiG9w0CCQUAMBQGCCqGSIb3DQMHBAg/3IqlExrJ8wSBkI8s
p+vPz4EKJWZc/ySVn2PXj3DFQzAfP6shEp8lj3OiVOXIsyW33a9iU9vWQ6nTjkdQ
QSW1I9UhYBqYy5DNeJyyXzL8S7NDQcCEb3vnnUyNSomXvD6IRqZ9buXedaWSUjSk
bc2cw9lEXCqDgnYZoKfZTfaxqYbUKe0IwPw8wRJJ/+j6SzFV3CHPI7kSI/vxgg==
-----END ENCRYPTED PRIVATE KEY-----
`;
  for (const pem of [legacy, pkcs8]) {
    eq(createPrivateKey({ key: pem, passphrase }).equals(key), true, "triple DES");
    throws(() => createPrivateKey(pem), "ERR_OSSL_CRYPTO_INTERRUPTED_OR_CANCELLED");
    throws(() => createPrivateKey({ key: pem, passphrase: "wrong" }), "ERR_OSSL_BAD_DECRYPT");
  }
  throws(() => createPrivateKey({ key: legacy.replace("CBC,", "CBC,x"), passphrase }), "ERR_OSSL_PEM_BAD_IV_CHARS");
}

// Generated keys.
deepEq(getCurves().filter((curve) => curves.includes(curve)), ["prime256v1", "secp256k1", "secp384r1", "secp521r1"]);
eq(generateKeyPairSync("rsa", { modulusLength: 1024, publicExponent: 3 }).publicKey.asymmetricKeyDetails.publicExponent, 3n);
throws(() => generateKeyPairSync("rsa", { modulusLength: 511 }));
throws(() => generateKeyPairSync("rsa", { modulusLength: 1024, publicExponent: 4 }));
throws(() => generateKeyPairSync("ec", { namedCurve: "foo" }), "ERR_CRYPTO_INVALID_CURVE");
throws(() => generateKeyPairSync("foo"), "ERR_INVALID_ARG_VALUE");
{
  const options = {
    namedCurve: "P-256",
    publicKeyEncoding: { type: "spki", format: "pem" },
    privateKeyEncoding: { type: "sec1", format: "der" },
  };
  const [error, publicKey, privateKey] = await callback((done) => generateKeyPair("ec", options, done));
  eq(error, null);
  const key = createPrivateKey({ key: privateKey, format: "der", type: "sec1" });
  eq(createPublicKey(key).equals(createPublicKey(publicKey)), true);
}
deepEq(Object.keys(await promisify(generateKeyPair)("ed25519")), ["publicKey", "privateKey"]);

// Conversions between `KeyObject` and `CryptoKey`.
{
  const key = createPrivateKey(rsa.pkcs8);
  const cryptoKey = key.toCryptoKey({ name: "RSA-PSS", hash: "SHA-256" }, true, ["sign"]);
  deepEq([cryptoKey.type, cryptoKey.algorithm.modulusLength], ["private", 2048]);
  eq(KeyObject.from(cryptoKey).equals(key), true);
  deepEq([types.isCryptoKey(cryptoKey), types.isKeyObject(cryptoKey)], [true, false]);
  deepEq([types.isCryptoKey(key), types.isKeyObject(key)], [false, true]);
  equal(sign("sha256", message, cryptoKey), decode(rsa.pkcs1Signature));
  throws(() => key.toCryptoKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign"]), DOMException);
  throws(() => createHmac("sha256", cryptoKey), "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
  throws(() => createHmac("sha256", key), "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
  eq(createSecretKey(message).equals(key), false);
}
