// The ciphers and secret keys of `node:crypto`, with ciphertexts computed by Node.

import crypto, {
  Cipheriv,
  Decipheriv,
  KeyObject,
  createCipheriv,
  createDecipheriv,
  createSecretKey,
  generateKey,
  generateKeySync,
  getCipherInfo,
  getCiphers,
} from "node:crypto";
import { pipeline } from "node:stream/promises";
import { eq, deepEq, throws, once } from "./harness.mjs";

const bytes = (length) => Buffer.from(Array.from({ length }, (_, index) => (index * 7 + 3) & 255));
const tagOptions = (name) => (/ccm/i.test(name) ? { authTagLength: 16 } : undefined);

// Every listed cipher decrypts what it encrypts, and its information is found by name and number.
for (const name of getCiphers()) {
  const info = getCipherInfo(name);
  deepEq(getCipherInfo(info.nid), info, `getCipherInfo of the nid of ${name}`);
  const key = bytes(info.keyLength);
  const iv = info.ivLength === undefined ? null : bytes(info.ivLength);
  const cipher = createCipheriv(name, key, iv, tagOptions(name));
  const ciphertext = Buffer.concat([cipher.update(bytes(48)), cipher.final()]);
  const decipher = createDecipheriv(name, key, iv, tagOptions(name));
  if (/[cg]cm|poly1305/i.test(name)) decipher.setAuthTag(cipher.getAuthTag());
  const plaintext = Buffer.concat([decipher.update(ciphertext), decipher.final()]);
  eq(plaintext.equals(bytes(48)), true, `${name} round trip`);
}

// GCM processes data and additional data in parts of any length.
{
  const encrypt = (dataSizes, additionalSizes) => {
    const cipher = createCipheriv("aes-256-gcm", bytes(32), bytes(17));
    const parts = (sizes) => {
      let start = 0;
      return sizes.map((size) => bytes(100).subarray(start, (start += size)));
    };
    for (const part of parts(additionalSizes)) cipher.setAAD(part);
    const output = parts(dataSizes).map((part) => cipher.update(part));
    return Buffer.concat([...output, cipher.final(), cipher.getAuthTag()]).toString("hex");
  };
  const whole = encrypt([53], [21]);
  eq(whole, "0dd7f9d59ee23395937b19650b672fa635d0b4a94d03e707c65aacbbf48fe4e68bb38871bbe1b8dbce834c63bb9830e6a3f080c59cf92aad00cceb50d642cdbb5188de95aa", "aes-256-gcm");
  eq(encrypt([1, 15, 17, 0, 20], [3, 0, 13, 5]), whole, "aes-256-gcm in parts");
}

// A message or tag that was changed isn't authentic.
for (const name of ["aes-128-gcm", "aes-128-ccm"]) {
  const options = { authTagLength: 12 };
  const cipher = createCipheriv(name, bytes(16), bytes(12), options);
  cipher.setAAD("additional", { plaintextLength: 7 });
  const ciphertext = cipher.update("message");
  cipher.final();
  const tag = cipher.getAuthTag();
  const decrypt = (additionalData, tag, ciphertext) => {
    const decipher = createDecipheriv(name, bytes(16), bytes(12), options);
    decipher.setAuthTag(tag).setAAD(additionalData, { plaintextLength: 7 });
    return decipher.update(ciphertext, undefined, "utf8") + decipher.final("utf8");
  };
  eq(decrypt("additional", tag, ciphertext), "message", `${name} with a short tag`);
  const changed = (buffer) => Buffer.from(buffer.map((byte, index) => byte ^ (index === 3)));
  for (const args of [["Additional", tag, ciphertext], ["additional", changed(tag), ciphertext], ["additional", tag, changed(ciphertext)]]) {
    const { message } = throws(() => decrypt(...args), Error, `${name} authentication`);
    eq(message, "Unsupported state or unable to authenticate data", `${name} authentication error`);
  }
}

// CBC without automatic padding, and its errors.
{
  const make = (create, padding) => create("aes-128-cbc", bytes(16), bytes(16)).setAutoPadding(padding);
  const ciphertext = make(createCipheriv, false).update(bytes(32), undefined, "hex");
  eq(ciphertext, "4d705945240d0c24f2b86e7d353272ffec1985b187f3312067f8983b4bcfd3f0", "aes-128-cbc without padding");
  const decipher = make(createDecipheriv, true);
  eq(decipher.update(ciphertext, "hex").length, 16, "the last block can contain padding");
  const error = throws(() => decipher.final(), "ERR_OSSL_BAD_DECRYPT", "invalid padding");
  eq(error.message, "error:1C800064:Provider routines::bad decrypt", "the message of OpenSSL's error");
  deepEq([error.library, error.reason], ["Provider routines", "bad decrypt"], "the properties of OpenSSL's error");
  throws(() => decipher.final(), "ERR_CRYPTO_INVALID_STATE", "final after final");
  const cipher = make(createCipheriv, false);
  cipher.update("a");
  throws(() => cipher.final(), "ERR_OSSL_WRONG_FINAL_BLOCK_LENGTH", "an incomplete block without padding");
}

// The strings of `update` and `final` are parts of one text.
{
  const cipher = createCipheriv("aes-128-ctr", bytes(16), bytes(16));
  const text = cipher.update(bytes(4), null, "base64") + cipher.update(bytes(4), null, "base64") + cipher.final("base64");
  eq(text, "bmQLAJu3mzY=", "base64 output in parts");
  const decipher = createDecipheriv("aes-128-ctr", bytes(16), bytes(16));
  decipher.update("bmQ", "base64", "latin1");
  throws(() => decipher.update("LA", "base64", "hex"), "ERR_INVALID_ARG_VALUE", "a different output encoding");
}

// The checks of the constructors, in Node's order.
for (const [args, code] of [
  [["aes-128-foo", bytes(16), bytes(16)], "ERR_CRYPTO_UNKNOWN_CIPHER"],
  [["aes-128-cbc", bytes(15), bytes(15)], "ERR_CRYPTO_INVALID_IV"],
  [["aes-128-cbc", bytes(15), bytes(16)], "ERR_CRYPTO_INVALID_KEYLEN"],
  [["aes-128-cbc", bytes(16)], "ERR_INVALID_ARG_TYPE"],
  [["aes-128-ccm", bytes(15), bytes(12)], "ERR_CRYPTO_INVALID_AUTH_TAG"],
  [["aes-128-gcm", bytes(16), bytes(12), { authTagLength: 5 }], "ERR_CRYPTO_INVALID_AUTH_TAG"],
  [["aes-128-gcm", bytes(16), bytes(12), { authTagLength: "5" }], "ERR_INVALID_ARG_VALUE"],
]) {
  throws(() => createCipheriv(...args), code, `createCipheriv ${args[0]}`);
}

// Ciphers are `Transform` streams.
{
  eq(Cipheriv("aes-128-ecb", bytes(16), null) instanceof Cipheriv, true, "Cipheriv without new");
  const cipher = createCipheriv("aes-256-cbc", bytes(32), bytes(16));
  const decipher = createDecipheriv("aes-256-cbc", bytes(32), bytes(16));
  eq(decipher instanceof Decipheriv, true, "createDecipheriv returns a Decipheriv");
  const chunks = [];
  const source = Array.from({ length: 50 }, (_, index) => bytes(index));
  await pipeline(source, cipher, decipher, async (output) => {
    for await (const chunk of output) chunks.push(chunk);
  });
  eq(Buffer.concat(chunks).equals(Buffer.concat(source)), true, "a pipeline of a cipher and a decipher");

  const failing = createDecipheriv("aes-256-cbc", bytes(32), bytes(16));
  const failure = once(failing, "error");
  failing.end(bytes(16));
  failing.resume();
  eq((await failure)[0].code, "ERR_OSSL_BAD_DECRYPT", "the error of final is emitted");
}

// `KeyObject`s and `CryptoKey`s are converted to each other and are keys of ciphers.
{
  const encrypt = (key) => createCipheriv("aes-128-ecb", key, null).update(bytes(16), undefined, "hex");
  const secret = createSecretKey(bytes(16));
  eq(encrypt(secret), encrypt(bytes(16)), "a KeyObject as the key");
  const cryptoKey = secret.toCryptoKey("AES-GCM", true, ["decrypt", "encrypt"]);
  deepEq(cryptoKey.algorithm, { name: "AES-GCM", length: 128 }, "the algorithm of toCryptoKey");
  deepEq(cryptoKey.usages, ["encrypt", "decrypt"], "the usages of toCryptoKey");
  eq(encrypt(cryptoKey), encrypt(secret), "a CryptoKey as the key");
  eq(KeyObject.from(cryptoKey).equals(secret), true, "KeyObject.from");
  throws(() => KeyObject.from(secret), "ERR_INVALID_ARG_TYPE", "KeyObject.from needs a CryptoKey");
  eq(throws(() => secret.toCryptoKey("AES-GCM", true, []), DOMException).name, "SyntaxError", "toCryptoKey without usages");
  eq(throws(() => secret.toCryptoKey("nope", true, []), DOMException).name, "NotSupportedError", "toCryptoKey with an unknown algorithm");

  // The ciphertexts of `node:crypto` and `crypto.subtle` are the same.
  const iv = bytes(12);
  const cipher = createCipheriv("aes-128-gcm", secret, iv);
  const ciphertext = Buffer.concat([cipher.update("text"), cipher.final(), cipher.getAuthTag()]);
  const web = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, cryptoKey, Buffer.from("text"));
  eq(Buffer.from(web).equals(ciphertext), true, "crypto.subtle has the same result");
}

// ChaCha20-Poly1305 processes data in parts of any length, and rejects changed data.
{
  const name = "chacha20-poly1305";
  const encrypt = (sizes) => {
    const cipher = createCipheriv(name, bytes(32), bytes(12));
    cipher.setAAD(bytes(20));
    let start = 0;
    const parts = sizes.map((size) => cipher.update(bytes(100).subarray(start, (start += size))));
    return Buffer.concat([...parts, cipher.final(), cipher.getAuthTag()]);
  };
  const whole = encrypt([100]);
  eq(whole.toString("hex"), "cbabf0bb3b5c0062e933e764cfba3e0142467dabfae5bd34667f8520620db6229a87f479695b182c996afac578d31ccebf21018d4f75de492b86711d391a9c10a21390bc80cebc20a2526e604150e1d1e3f764480d598fe398487fefb77992bfecdcdc38d765191886e5746fa9fdaf3dca9a68dc", name);
  eq(encrypt([1, 0, 63, 17, 19]).equals(whole), true, `${name} in parts`);
  const decrypt = (data, additional, tag) => {
    const decipher = createDecipheriv(name, bytes(32), bytes(12), { authTagLength: 16 });
    decipher.setAAD(additional);
    if (tag) decipher.setAuthTag(tag);
    return Buffer.concat([decipher.update(data), decipher.final()]);
  };
  const [data, tag] = [whole.subarray(0, 100), whole.subarray(100)];
  const changed = (value) => Buffer.from(value.map((byte, index) => (index === 3 ? byte ^ 1 : byte)));
  eq(decrypt(data, bytes(20), tag).equals(bytes(100)), true, `${name} decrypts`);
  throws(() => decrypt(changed(data), bytes(20), tag), Error, "changed data");
  throws(() => decrypt(data, bytes(19), tag), Error, "changed additional data");
  throws(() => decrypt(data, bytes(20), changed(tag)), Error, "a changed tag");
  throws(() => decrypt(data, bytes(20)), Error, "no tag");
  throws(() => createCipheriv(name, bytes(32), bytes(13)), "ERR_CRYPTO_INVALID_IV", "an IV that is too long");
}

// Generated keys.
eq(generateKeySync("aes", { length: 192 }).symmetricKeySize, 24, "generateKeySync for AES");
eq(generateKeySync("hmac", { length: 123 }).symmetricKeySize, 15, "generateKeySync for HMAC rounds down");
throws(() => generateKeySync("aes", { length: 64 }), "ERR_INVALID_ARG_VALUE", "an invalid AES key length");
throws(() => generateKeySync("rsa", { length: 2048 }), "ERR_INVALID_ARG_VALUE", "an invalid key type");
const [error, generated] = await new Promise((resolve) => generateKey("aes", { length: 256 }, (...args) => resolve(args)));
eq(error, null, "generateKey calls back without an error");
eq(generated.export().length, 32, "generateKey for AES");

eq(getCipherInfo("aes-128-cbc", { keyLength: 32 }), undefined, "getCipherInfo with an unsupported key length");
eq(getCipherInfo("aes-128-ccm", { ivLength: 14 }), undefined, "getCipherInfo with an unsupported IV length");
