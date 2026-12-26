// Diffie-Hellman and prime numbers of `node:crypto`, with values computed by Node.

import crypto, {
  DiffieHellman,
  DiffieHellmanGroup,
  checkPrime,
  checkPrimeSync,
  createDiffieHellman,
  createDiffieHellmanGroup,
  createPrivateKey,
  createPublicKey,
  diffieHellman,
  generateKeyPairSync,
  generatePrime,
  generatePrimeSync,
  getDiffieHellman,
} from "node:crypto";
import { promisify } from "node:util";
import { deepEq, eq, throws } from "./harness.mjs";

// The groups.
for (const [name, size, digest] of [
  ["modp1", 96, "4989e5469b40416dc5afb739c747e32b40cc5c77"],
  ["modp2", 128, "c033bd4351fba3732545ea2e016d52b0fc3e69ec"],
  ["modp5", 192, "49ecaba9727a1af0636082c467485a1a9a04b669"],
  ["modp14", 256, "b95c799aa5dd388c6df5e72398cb9d7df40519e4"],
  ["modp15", 384, "941a047738fe55333369e2b386b6d618c9fca5ff"],
  ["modp16", 512, "2d8abef2bff635f80498b7b5e9576d520e523ef6"],
  ["modp17", 768, "530d2c7cb09e547f2f501265aadc846fbbccf2c3"],
  ["modp18", 1024, "016170c528b306c9bb17b5ffacab0fe7eacad705"],
]) {
  const group = getDiffieHellman(name);
  deepEq([group.getPrime().length, crypto.hash("sha1", group.getPrime()), group.getGenerator("hex")], [size, digest, "02"], name);
}
eq(createDiffieHellmanGroup, getDiffieHellman, "createDiffieHellmanGroup");
eq(getDiffieHellman("MODP14") instanceof DiffieHellmanGroup, true, "names are compared without regard to case");
eq("setPrivateKey" in getDiffieHellman("modp14"), false, "a group doesn't have setPrivateKey");
throws(() => getDiffieHellman("modp3"), "ERR_CRYPTO_UNKNOWN_DH_GROUP", "an unknown group");

// Two parties compute the same secret.
{
  const prime = getDiffieHellman("modp5").getPrime();
  const alice = createDiffieHellman(prime);
  const bob = createDiffieHellman(prime.toString("base64"), "base64", 2);
  eq(alice instanceof DiffieHellman && alice.verifyError, 0, "verifyError");
  throws(() => alice.getPublicKey(), "ERR_CRYPTO_INVALID_STATE", "a public key before generateKeys");
  const [a, b] = [alice.generateKeys(), bob.generateKeys("hex")];
  eq(alice.computeSecret(b, "hex", "hex"), bob.computeSecret(a).toString("hex"), "the shared secret");
  throws(() => alice.computeSecret(Buffer.alloc(0)), "ERR_CRYPTO_INVALID_KEYLEN", "an empty key");
  for (const value of [Buffer.from([0]), Buffer.from([1]), prime]) {
    throws(() => alice.computeSecret(value), "ERR_CRYPTO_INVALID_KEYLEN", "a key that isn't in the group");
  }
}

// The keys of a private key that is set, and a secret whose size is the size of the prime.
{
  const dh = createDiffieHellman(getDiffieHellman("modp2").getPrime());
  dh.setPrivateKey("0102030405", "hex");
  eq(crypto.hash("sha1", dh.generateKeys()), "9587ccb40a6d8b0320f2db43b2968d75161dd882", "the public key");
  eq(crypto.hash("sha1", dh.computeSecret("03", "hex")), "47cd67cc448893ee693e9a10441720be9fb43f49", "the secret");
  dh.setPrivateKey("02", "hex");
  eq(dh.computeSecret("03", "hex", "hex"), "09".padStart(256, "0"), "a small secret is padded");
}

// Primes that aren't suitable.
deepEq([["17", 2], ["1d", 2], ["17", 5]].map(([prime, generator]) => createDiffieHellman(prime, "hex", generator).verifyError), [128,130,128], "verifyError of small primes");
throws(() => createDiffieHellman(1), Error, "a size of 1 bit");
throws(() => createDiffieHellman("17", "hex", 1), Error, "the generator 1");
throws(() => createDiffieHellman({}), "ERR_INVALID_ARG_TYPE", "an object");
eq(createDiffieHellman(512).getPrime().length, 64, "a generated prime");

// Keys.
{
  const [a, b] = [0, 1].map(() => generateKeyPairSync("dh", { group: "modp14" }));
  deepEq([a.publicKey.asymmetricKeyType, a.privateKey.asymmetricKeyType], ["dh", "dh"], "the type of the keys");
  const secret = diffieHellman({ privateKey: a.privateKey, publicKey: b.publicKey });
  eq(secret.equals(diffieHellman({ privateKey: b.privateKey, publicKey: a.publicKey })), true, "the secret of keys");
  const spki = a.publicKey.export({ type: "spki", format: "pem" });
  const pkcs8 = a.privateKey.export({ type: "pkcs8", format: "pem" });
  eq(createPublicKey(spki).equals(a.publicKey), true, "a public key in PEM");
  eq(createPrivateKey(pkcs8).equals(a.privateKey), true, "a private key in PEM");
  eq(createPublicKey(pkcs8).equals(a.publicKey), true, "the public key of a private key");
  const other = generateKeyPairSync("dh", { prime: getDiffieHellman("modp2").getPrime(), generator: 2 });
  throws(() => diffieHellman({ privateKey: a.privateKey, publicKey: other.publicKey }), "ERR_OSSL_MISMATCHING_DOMAIN_PARAMETERS", "keys of other groups");
  throws(() => diffieHellman({ privateKey: a.privateKey, publicKey: generateKeyPairSync("x25519").publicKey }), "ERR_CRYPTO_INCOMPATIBLE_KEY", "keys of other types");
  throws(() => crypto.sign("sha256", Buffer.from("a"), a.privateKey), Error, "a signature with a Diffie-Hellman key");
}

// Primes.
{
  const primes = [2n, 3n, 65537n, 2n ** 127n - 1n];
  // The last numbers are Carmichael numbers and a strong pseudoprime to the first four bases.
  const composites = [0n, 1n, 4n, 561n, 41041n, 3215031751n];
  for (const [list, expected] of [[primes, true], [composites, false]]) {
    for (const value of list) eq(checkPrimeSync(value), expected, `checkPrimeSync of ${value}`);
  }
  eq(checkPrimeSync(Buffer.from([1, 0, 1]), { checks: 10 }), true, "checkPrimeSync of bytes");
  eq(await promisify(checkPrime)(97n), true, "checkPrime");
  const value = generatePrimeSync(64, { bigint: true });
  deepEq([typeof value, value.toString(2).length, checkPrimeSync(value)], ["bigint", 64, true], "generatePrimeSync");
  const safe = generatePrimeSync(48, { bigint: true, safe: true });
  eq(checkPrimeSync((safe - 1n) / 2n), true, "a safe prime");
  eq(generatePrimeSync(64, { bigint: true, add: 30n, rem: 7n }) % 30n, 7n, "a prime with a remainder");
  const bytes = await promisify(generatePrime)(33);
  eq(bytes instanceof ArrayBuffer && bytes.byteLength, 5, "generatePrime");
  throws(() => generatePrimeSync(0), "ERR_OUT_OF_RANGE", "a size of 0 bits");
  throws(() => generatePrimeSync(8, { add: 512n }), "ERR_OUT_OF_RANGE", "a step larger than the prime");
  throws(() => checkPrimeSync("a"), "ERR_INVALID_ARG_TYPE", "text");
  throws(() => checkPrimeSync(-1n), "ERR_OUT_OF_RANGE", "a negative number");
}
