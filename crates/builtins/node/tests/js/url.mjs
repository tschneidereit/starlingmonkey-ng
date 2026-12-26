// `node:url`, beyond what the passing `test-url-*.js` tests of Node.js check.

import url, { fileURLToPath, pathToFileURL, URL as UrlExport } from "node:url";
import { deepEq, eq, throws } from "./harness.mjs";

eq(UrlExport, URL, "URL is the global's");
eq(url.URLSearchParams, URLSearchParams, "URLSearchParams is the global's");

const notUrl = throws(() => fileURLToPath("not a url"), "ERR_INVALID_URL", "invalid URL");
eq(notUrl.input, "not a url", "the invalid URL error's input");
eq(String(notUrl), "TypeError: Invalid URL", "fileURLToPath throws the URL constructor's error");
eq(pathToFileURL("/x/a[b]c^d|e~f\"g").href, "file:///x/a%5Bb%5Dc%5Ed%7Ce%7Ef%22g", "pathToFileURL encodes Node's unsafe characters");
const fileUrl = pathToFileURL("/tmp/a b#c?d%e");
eq(fileUrl instanceof URL, true, "pathToFileURL returns a URL");
eq(fileUrl.href, "file:///tmp/a%20b%23c%3Fd%25e", "pathToFileURL encodes");
// Control characters, the characters around the encoded ones, and non-ASCII characters.
for (const [path, href] of [
  ["/\0\x01\t\n\v\r\x1f \x7fz", "/%00%01%09%0A%0B%0D%1F%20%7Fz"],
  ["/!\"#$%&'()*+,;<=>?@[\\]^_`{|}~", "/!%22%23$%25&'()*+,;%3C=%3E%3F@%5B%5C%5D%5E_%60%7B%7C%7D%7E"],
  ["/\x80é☃😀", "/%C2%80%C3%A9%E2%98%83%F0%9F%98%80"],
  ["/a\x01\x1f", "/a"],
  ["/a\x01\t", "/a%01%09"],
  ["/a\0", "/a%00"],
  ["/a\t\n\r ", "/a%09%0A%0D%20"],
  ["/a\x01/", "/a%01/"],
]) {
  eq(pathToFileURL(path).href, `file://${href}`, `pathToFileURL of ${JSON.stringify(path)}`);
}
eq(pathToFileURL("/dir/").href, "file:///dir/", "trailing slash is kept");
eq(fileURLToPath(pathToFileURL("/tmp/a b#c")), "/tmp/a b#c", "round trip");

eq(url.parse("//host/p", false, true).host, "host", "slashesDenoteHost");
eq(url.parse("//host/p").host, null, "no host without slashesDenoteHost");
const long = url.parse(`http://[${"a".repeat(300)}]/p`);
deepEq([long.host, long.hostname, long.pathname, long.href], ["", "", "/p", "http:///p"], "a bracketed host over 255 characters");

eq(url.format({ protocol: "https", hostname: "example.com", pathname: "/x", query: { a: 1 } }), "https://example.com/x?a=1", "format(object)");
eq(url.format({ protocol: "http:", host: "x", pathname: "/p", href: "http://y/z" }), "http://x/p", "format formats an object with an href from its fields");
eq(url.domainToASCII("español.com"), "xn--espaol-zwa.com", "domainToASCII");
eq(url.domainToUnicode("xn--espaol-zwa.com"), "español.com", "domainToUnicode");

eq(throws(() => url.parse("http://\uff03"), "ERR_INVALID_URL", "url.parse of an invalid host").input, "http://\uff03", "url.parse's error has the input");
{
  const resolved = url.resolveObject("http://a/b?x=1#h", { slashes: true, host: "c", pathname: "/d" });
  deepEq([resolved.hostname, resolved.search, resolved.path, resolved.href], ["a", "?x=1", "/b?x=1", "http://c/d?x=1"], "resolveObject keeps the fields the relative object lacks");
  const mailto = url.resolveObject("http://a/b?x=1#h", { protocol: "mailto:", pathname: "x@y" });
  deepEq([mailto.href, mailto.slashes, mailto.host], ["mailto://a/x@y?x=1", true, "a"], "resolveObject with only a protocol and a pathname");
}

// `Url.prototype.parse` keeps the fields a parse doesn't assign.
{
  const parsed = new url.Url();
  parsed.parse("http://a/b");
  parsed.parse("/x");
  deepEq([parsed.protocol, parsed.host, parsed.pathname, parsed.href], ["http:", "a", "/x", "/x"], "re-parse");
}
throws(() => url.resolveObject("http://a/b", undefined), TypeError, "resolveObject of undefined");
throws(() => url.resolveObject("http://a/b", null), TypeError, "resolveObject of null");
deepEq([url.parse.name, url.format.name, url.resolve.name, url.resolveObject.name], ["urlParse", "urlFormat", "urlResolve", "urlResolveObject"], "legacy function names");
eq(
  Object.keys(url).join(),
  "Url,parse,resolve,resolveObject,format,URL,URLPattern,URLSearchParams,domainToASCII,domainToUnicode,pathToFileURL,fileURLToPath,fileURLToPathBuffer,urlToHttpOptions",
  "key order",
);
throws(() => fileURLToPath({ href: "file:///a", protocol: "file:" }), "ERR_INVALID_FILE_URL_HOST", "fileURLToPath reads hostname");
eq(fileURLToPath({ href: "file:///a", protocol: "file:", hostname: "", pathname: "/b" }), "/b", "fileURLToPath reads pathname");
deepEq(
  [null, true, { valueOf() { return 7; }, toString() { return "x"; } }].map((port) => url.urlToHttpOptions({ port }).port),
  [0, 1, 7],
  "urlToHttpOptions converts port with Number",
);
eq(url.domainToASCII(undefined), "undefined", "domainToASCII(undefined)");
eq(url.domainToUnicode(undefined), "undefined", "domainToUnicode(undefined)");
throws(() => url.domainToASCII(), "ERR_MISSING_ARGS", "domainToASCII()");
throws(() => url.format(new URL("http://a/"), []), "ERR_INVALID_ARG_TYPE", "format rejects array options");
throws(() => url.format(new URL("http://a/"), () => {}), "ERR_INVALID_ARG_TYPE", "format rejects function options");
eq(url.format({ protocol: "http", host: "h", auth: "a:b:c", pathname: "p#q", search: "s#" }), "http://a:b:c@h/p%23q?s%23", "format");
eq(url.parse("http://a\t\t\nb.com/x\ty").href, "http://ab.com/x%09y", "parse removes tabs and line breaks before the path");
eq(url.parse("http://u\t@h\tost:80/").host, "host:80", "parse removes tabs around the auth");

// `fileURLToPathBuffer` keeps bytes that aren't UTF-8.
{
  const { fileURLToPathBuffer } = url;
  eq(fileURLToPathBuffer("file:///a%FF%2f%zz").toString("hex"), "2f61ff2f257a7a", "the bytes of the path");
  throws(() => fileURLToPathBuffer("http://a/"), "ERR_INVALID_URL_SCHEME", "a URL that isn't a file URL");
  throws(() => fileURLToPathBuffer(1), "ERR_INVALID_ARG_TYPE", "a number");
}
