// `X509Certificate`, with a certificate made by OpenSSL and the certificates of
// `crates/platform/tests/fixtures/tls`. The expected values are from Node.

import crypto, { X509Certificate, createPrivateKey, createPublicKey, createSign, createVerify } from "node:crypto";
import fs from "node:fs";
import { inspect } from "node:util";
import { deepEq, eq, throws } from "./harness.mjs";

const fixture = (name) => fs.readFileSync(new URL(`../../../../platform/tests/fixtures/tls/${name}.pem`, import.meta.url));
const pem = `-----BEGIN CERTIFICATE-----
MIIDGTCCAr6gAwIBAgIDCgsMMAoGCCqGSM49BAMCMHcxCzAJBgNVBAYTAkRFMRMw
EQYDVQQKDApab8OrLCBJbmMuMQwwCgYDVQQLDANvbmUxDDAKBgNVBAsMA3R3bzEW
MBQGA1UEAwwNKi5leGFtcGxlLmNvbTEfMB0GCSqGSIb3DQEJARYQSW5mb0BFeGFt
cGxlLmNvbTAgFw0yMDAxMDEwMDAwMDBaGA8yMjAwMDEwMTAwMDAwMFowdzELMAkG
A1UEBhMCREUxEzARBgNVBAoMClpvw6ssIEluYy4xDDAKBgNVBAsMA29uZTEMMAoG
A1UECwwDdHdvMRYwFAYDVQQDDA0qLmV4YW1wbGUuY29tMR8wHQYJKoZIhvcNAQkB
FhBJbmZvQEV4YW1wbGUuY29tMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE8YSG
o4Haqj6LkVMdcfrf8KYrG42+TUfJNQ1GsWiU8urMPYoGFRxYEh6m8zAffdSrBciv
Q0OSkTQrWDBo4laIwqOCATUwggExMIGCBgNVHREEezB5gg0qLmV4YW1wbGUuY29t
ghJhLnRlc3QsIEROUzpiLnRlc3SHBH8AAAGHEAAAAAAAAAAAAAAAAAAAAAGBEElu
Zm9ARXhhbXBsZS5jb22GFGh0dHBzOi8vZXhhbXBsZS5jb20voBQGCisGAQQBgjcU
AgOgBgwEdXNlcjBeBggrBgEFBQcBAQRSMFAwJAYIKwYBBQUHMAGGGGh0dHA6Ly9v
Y3NwLmV4YW1wbGUuY29tLzAoBggrBgEFBQcwAoYcaHR0cDovL2NhLmV4YW1wbGUu
Y29tL2NhLmNydDAdBgNVHSUEFjAUBggrBgEFBQcDAQYIKwYBBQUHAwIwDAYDVR0T
AQH/BAIwADAdBgNVHQ4EFgQUs5HYzDg9KZ5F/MSozO+LIvvGO90wCgYIKoZIzj0E
AwIDSQAwRgIhAMf9prMmtQsxLWitzhIiVLrUW+na6+i9TrD7L81zd+q4AiEA6RqQ
MX0s7Kiyo1v90pYv+APWDfx92Le403y7lwz9W0w=
-----END CERTIFICATE-----
`;
const certificate = new X509Certificate(pem);
const [leaf, root, chain] = ["leaf", "root", "chain"].map((name) => new X509Certificate(fixture(name)));
const name = "C=DE\nO=Zoë\\, Inc.\nOU=one\nOU=two\nCN=*.example.com\nemailAddress=Info@Example.com";
const alternativeNames = 'DNS:*.example.com, DNS:"a.test\\u002c DNS:b.test", IP Address:127.0.0.1, ' +
  "IP Address:0:0:0:0:0:0:0:1, email:Info@Example.com, URI:https://example.com/, othername:UPN:user";

// The properties.
deepEq([certificate.subject, certificate.issuer], [name, name], "the names");
eq(certificate.subjectAltName, alternativeNames, "subjectAltName");
eq(certificate.infoAccess, "OCSP - URI:http://ocsp.example.com/\nCA Issuers - URI:http://ca.example.com/ca.crt", "infoAccess");
deepEq([leaf.infoAccess, root.subjectAltName, leaf.keyUsage, leaf.issuerCertificate], [undefined, undefined, undefined, undefined], "missing fields");
deepEq([certificate.validFrom, certificate.validTo], ["Jan  1 00:00:00 2020 GMT", "Jan  1 00:00:00 2200 GMT"], "the dates");
deepEq([certificate.validFromDate, certificate.validToDate], ["2020-01-01T00:00:00.000Z", "2200-01-01T00:00:00.000Z"], "the dates as `Date`");
eq(certificate.validFromDate instanceof Date, true, "validFromDate");
eq(certificate.fingerprint, "9C:A1:24:70:CC:99:17:71:A2:A0:D2:32:32:35:B9:C1:AD:EB:20:61", "fingerprint");
for (const [property, digest] of [["fingerprint", "sha1"], ["fingerprint256", "sha256"], ["fingerprint512", "sha512"]]) {
  eq(certificate[property].replaceAll(":", "").toLowerCase(), crypto.hash(digest, certificate.raw), property);
}
deepEq(certificate.keyUsage, ["1.3.6.1.5.5.7.3.1", "1.3.6.1.5.5.7.3.2"], "keyUsage");
eq(certificate.serialNumber, "0A0B0C", "serialNumber");
deepEq([certificate.signatureAlgorithm, certificate.signatureAlgorithmOid], ["ecdsa-with-SHA256", "1.2.840.10045.4.3.2"], "the signature algorithm");
deepEq([certificate.ca, leaf.ca, root.ca], [false, false, true], "ca");
eq(certificate.publicKey.equals(createPublicKey(fixture("key"))), true, "publicKey");
eq(certificate.publicKey, certificate.publicKey, "publicKey is the same object each time");
deepEq([certificate.toString(), certificate.toJSON()], [pem, pem], "toString and toJSON");
eq(new X509Certificate(certificate.raw).toString(), pem, "a certificate in DER");
eq(Object.keys(certificate).length, 0, "the certificate doesn't have own properties");
{
  const legacy = certificate.toLegacyObject();
  deepEq(legacy.subject, { C: "DE", O: "Zoë, Inc.", OU: ["one", "two"], CN: "*.example.com", emailAddress: "Info@Example.com" }, "the subject of toLegacyObject");
  deepEq([legacy.subjectaltname, legacy.ca, legacy.bits, legacy.nistCurve], [alternativeNames, false, 256, "P-256"], "toLegacyObject");
  deepEq(legacy.infoAccess, { "OCSP - URI": ["http://ocsp.example.com/"], "CA Issuers - URI": ["http://ca.example.com/ca.crt"] }, "the infoAccess of toLegacyObject");
}

// Errors.
throws(() => new X509Certificate("x"), "ERR_OSSL_PEM_NO_START_LINE", "text that isn't a certificate");
throws(() => new X509Certificate(1), "ERR_INVALID_ARG_TYPE", "a number");
throws(() => certificate.checkHost(1), "ERR_INVALID_ARG_TYPE", "checkHost");
throws(() => certificate.checkHost("a", { subject: "x" }), "ERR_INVALID_ARG_VALUE", "an invalid subject option");
throws(() => certificate.checkPrivateKey(certificate.publicKey), "ERR_INVALID_ARG_VALUE", "a public key for checkPrivateKey");
throws(() => certificate.verify(createPrivateKey(fixture("key"))), "ERR_INVALID_ARG_VALUE", "a private key for verify");
throws(() => certificate.checkIssued({}), "ERR_INVALID_ARG_TYPE", "checkIssued");
throws(() => Object.getOwnPropertyDescriptor(X509Certificate.prototype, "subject").get.call({}), TypeError, "a foreign receiver");

// The checks for names.
for (const [host, options, expected] of [
  ["www.example.com", undefined, "*.example.com"],
  ["WWW.Example.com", undefined, "*.example.com"],
  ["example.com", undefined, undefined],
  ["a.b.example.com", undefined, undefined],
  ["www.example.com", { wildcards: false }, undefined],
  [".example.com", undefined, "*.example.com"],
  [".example.com", { singleLabelSubdomains: true }, "*.example.com"],
  ["www.example.org", { subject: "always" }, undefined],
  ["b.test", undefined, undefined],
]) {
  eq(certificate.checkHost(host, options), expected, `checkHost of ${host} with ${JSON.stringify(options)}`);
}
{
  // Without alternative names, the common name is used unless `subject` is `never`.
  const withoutNames = new X509Certificate(fixture("v1"));
  deepEq(["default", "always", "never"].map((subject) => withoutNames.checkHost("localhost", { subject }) ?? null), ["localhost", "localhost", null], "the subject option");
}
deepEq(["Info@example.COM", "info@example.com", "Info@example.org"].map((address) => certificate.checkEmail(address) ?? null), ["Info@example.COM", null, null], "checkEmail");
deepEq(["127.0.0.1", "::1", "0:0::1", "127.0.0.2"].map((address) => certificate.checkIP(address) ?? null), ["127.0.0.1", "::1", "0:0::1", null], "checkIP");
throws(() => certificate.checkIP("x"), "ERR_INVALID_ARG_VALUE", "checkIP of a name");

// The checks with other certificates and keys.
deepEq([leaf.checkIssued(root), root.checkIssued(root), chain.checkIssued(root), root.checkIssued(leaf)], [true, true, false, false], "checkIssued");
deepEq([leaf.verify(root.publicKey), chain.verify(root.publicKey), leaf.verify(leaf.publicKey)], [true, false, false], "verify");
eq(leaf.checkPrivateKey(createPrivateKey(fixture("key"))), true, "checkPrivateKey");
eq(root.checkPrivateKey(createPrivateKey(fixture("key"))), false, "checkPrivateKey with another key");

// A certificate can be cloned and inspected.
{
  const copy = structuredClone({ certificates: [certificate, certificate] }).certificates[0];
  eq(copy instanceof X509Certificate && copy !== certificate, true, "a clone");
  eq(copy.toString(), pem, "the certificate of the clone");
  const { port1, port2 } = new MessageChannel();
  const received = new Promise((resolve) => port2.addEventListener("message", (event) => resolve(event.data), { once: true }));
  port2.start();
  port1.postMessage(certificate);
  eq((await received).fingerprint256, certificate.fingerprint256, "a certificate that was sent");
  port1.close();
  const text = inspect(certificate);
  eq(text.startsWith("X509Certificate {\n  subject: 'C=DE\\n' +\n"), true, "inspect");
  eq(text.endsWith("  serialNumber: '0A0B0C',\n  signatureAlgorithm: 'ecdsa-with-SHA256',\n  signatureAlgorithmOid: '1.2.840.10045.4.3.2'\n}"), true, "the end of inspect");
}

// A certificate as the key of a signature.
{
  const signature = createSign("sha256").update("message").sign(fixture("key"));
  for (const key of [pem, Buffer.from(pem), createPublicKey(pem), { key: pem, format: "pem" }]) {
    eq(createVerify("sha256").update("message").verify(key, signature), true, "createVerify with a certificate");
    eq(crypto.verify("sha256", Buffer.from("message"), key, signature), true, "verify with a certificate");
    eq(crypto.verify("sha256", Buffer.from("other"), key, signature), false, "verify of another message");
  }
  eq(crypto.verify("sha256", Buffer.from("message"), fixture("root"), signature), false, "verify with another certificate");
}
