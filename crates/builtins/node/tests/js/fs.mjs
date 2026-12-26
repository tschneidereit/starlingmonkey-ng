// `node:fs` and `node:fs/promises`, in a temporary directory under `/tmp`, which the wasm runner
// preopens. Error shapes are Node's.

import fs, {
  closeSync,
  constants,
  createReadStream,
  createWriteStream,
  existsSync,
  mkdirSync,
  openSync,
  promises,
  readdirSync,
  readFileSync,
  readSync,
  rmSync,
  statSync,
  writeFileSync,
  writeSync,
} from "node:fs";
import fsp from "node:fs/promises";
import { pipeline } from "node:stream/promises";
import util, { inspect } from "node:util";
import { eq, deepEq, throws, within } from "./harness.mjs";

const wasm = process.arch === "wasm32";
const warnings = [];
process.on("warning", (warning) => warnings.push(warning.code));
const dir = fs.mkdtempSync("/tmp/starling-fs-");
const file = `${dir}/file.txt`;
const sorted = (names) => [...names].sort();
const failure = (fn) => {
  try {
    fn();
  } catch (error) {
    return error;
  }
  throw new Error("expected an error");
};

try {
  // Reading and writing whole files.
  eq(/^\/tmp\/starling-fs-[A-Za-z0-9]{6}$/.test(dir), true, "mkdtemp appends six characters");
  writeFileSync(file, "héllo");
  eq(readFileSync(file, "utf8"), "héllo", "writeFileSync and readFileSync with an encoding");
  eq(readFileSync(file, { encoding: "hex" }), "68c3a96c6c6f", "encoding option");
  eq(Buffer.isBuffer(readFileSync(file)), true, "readFileSync returns a Buffer without an encoding");
  fs.appendFileSync(file, Buffer.from(" world"));
  eq(readFileSync(new URL(`file://${file}`), "utf8"), "héllo world", "appendFileSync, and file: URLs");
  writeFileSync(file, "x", { flag: "a" });
  eq(readFileSync(Buffer.from(file), "latin1").length, 13, "the flag option, and Buffer paths");
  eq(existsSync(file) && !existsSync(`${dir}/missing`) && !existsSync({}), true, "existsSync");

  // Stats.
  const stats = statSync(file);
  eq(stats instanceof fs.Stats, true, "Stats");
  eq(stats.isFile() && !stats.isDirectory() && statSync(dir).isDirectory(), true, "isFile and isDirectory");
  eq(stats.size, 13, "size");
  eq(stats.mode & constants.S_IFMT, constants.S_IFREG, "the mode's type bits");
  eq(stats.mtime instanceof Date && stats.mtime === stats.mtime, true, "mtime is a cached Date");
  eq(stats.mtime.getTime(), Math.round(stats.mtimeMs), "mtime matches mtimeMs");
  eq(statSync(`${dir}/missing`, { throwIfNoEntry: false }), undefined, "throwIfNoEntry");
  {
    const big = statSync(file, { bigint: true });
    eq([big.size, big.ino, big.dev].join(), [13, stats.ino, stats.dev].join(), "stats with bigint");
    eq(typeof big.size, "bigint", "the type of a field of stats with bigint");
    eq(big.mtimeMs, BigInt(Math.floor(stats.mtimeMs)), "mtimeMs with bigint");
    eq(big.mtimeNs / 1000000n, big.mtimeMs, "mtimeNs");
    eq(big.mtime.getTime(), Number(big.mtimeMs), "mtime with bigint");
    eq(big.isFile() && !big.isDirectory(), true, "isFile and isDirectory with bigint");
    eq(big.constructor.name, "BigIntStats", "BigIntStats");
    const base = Object.getPrototypeOf(fs.Stats.prototype);
    eq(Object.getPrototypeOf(big.constructor.prototype) === base, true, "both classes extend StatsBase");
    const fd = openSync(file);
    const others = [
      fs.lstatSync(file, { bigint: true }),
      fs.fstatSync(fd, { bigint: true }),
      await fsp.stat(file, { bigint: true }),
      await util.promisify(fs.fstat)(fd, { bigint: true }),
    ];
    closeSync(fd);
    eq(others.every((other) => other.ino === big.ino), true, "the other functions with bigint");
  }
  // Device and inode numbers tell files apart.
  {
    const [link, other] = [`${dir}/hard-link`, `${dir}/other-file`];
    fs.linkSync(file, link);
    writeFileSync(other, "");
    const linked = statSync(link);
    eq(stats.dev !== 0 && stats.ino !== 0, true, "dev and ino aren't 0");
    deepEq([linked.dev, linked.ino], [stats.dev, stats.ino], "hard links have one inode number");
    eq(statSync(other).ino === stats.ino, false, "files have different inode numbers");
    fs.copyFileSync(file, link);
    eq(readFileSync(file, "utf8").length, 12, "copyFileSync onto a hard link of the source keeps the file");
    const copied = await fsp.cp(file, link).catch((error) => error.code);
    eq(copied, "ERR_FS_CP_EINVAL", "cp onto a hard link of the source");
    fs.unlinkSync(link);
    fs.unlinkSync(other);
  }

  // Errors.
  const missing = failure(() => readFileSync(`${dir}/missing`));
  eq(missing.message, `ENOENT: no such file or directory, open '${dir}/missing'`, "error message");
  deepEq(Object.keys(missing), ["errno", "code", "syscall", "path"], "error properties");
  eq(missing.errno, -2, "errno");
  const renamed = failure(() => fs.renameSync(`${dir}/a`, `${dir}/b`));
  deepEq([renamed.code, renamed.syscall, renamed.dest], ["ENOENT", "rename", `${dir}/b`], "dest");
  throws(() => readFileSync(123.5), "ERR_INVALID_ARG_TYPE", "path types");
  throws(() => openSync(file, "q"), "ERR_INVALID_ARG_VALUE", "flags");
  throws(() => readFileSync(file, "bogus"), "ERR_INVALID_ARG_VALUE", "encodings");
  eq(failure(() => readFileSync(dir)).code, "EISDIR", "reading a directory");
  eq(failure(() => writeFileSync(file, "", { flag: "wx" })).code, "EEXIST", "exclusive flags");

  // Directories.
  eq(mkdirSync(`${dir}/a/b/c`, { recursive: true }), `${dir}/a`, "recursive mkdir returns the first directory");
  eq(mkdirSync(`${dir}/a/b/c`, { recursive: true }), undefined, "recursive mkdir of an existing directory");
  eq(failure(() => mkdirSync(`${dir}/a`)).code, "EEXIST", "mkdir of an existing directory");
  const notDir = failure(() => mkdirSync(`${file}/x/y`, { recursive: true }));
  deepEq([notDir.code, notDir.path], ["ENOTDIR", `${file}/x/y`], "recursive mkdir below a file names the path");
  writeFileSync(`${dir}/a/b/inner.txt`, "");
  deepEq(sorted(readdirSync(dir)), ["a", "file.txt"], "readdirSync");
  deepEq(sorted(readdirSync(dir, { recursive: true })), ["a", "a/b", "a/b/c", "a/b/inner.txt", "file.txt"], "recursive readdir");
  const entries = readdirSync(dir, { withFileTypes: true }).sort((x, y) => (x.name < y.name ? -1 : 1));
  deepEq(entries.map((entry) => [entry.name, entry.isDirectory(), entry.isFile(), entry.parentPath]), [
    ["a", true, false, dir],
    ["file.txt", false, true, dir],
  ], "Dirent");
  eq(entries[0] instanceof fs.Dirent, true, "Dirent instances");
  eq(failure(() => fs.rmdirSync(`${dir}/a`)).code, "ENOTEMPTY", "rmdir of a non-empty directory");
  const isDirectory = failure(() => rmSync(`${dir}/a`));
  deepEq([isDirectory.name, isDirectory.code, isDirectory.syscall], ["SystemError", "ERR_FS_EISDIR", "rm"], "rm of a directory");
  // `errno`, `syscall` and `path` are accessors over `info`, and `dest` is absent without one.
  eq(Object.getOwnPropertyDescriptor(isDirectory, "errno").get !== undefined, true, "errno is an accessor");
  eq("dest" in isDirectory, false, "a SystemError without a dest");
  eq(inspect(isDirectory).startsWith("SystemError [ERR_FS_EISDIR]: "), true, "the stack header of a SystemError has its code");
  isDirectory.path = "elsewhere";
  eq(Buffer.isBuffer(isDirectory.info.path), true, "setting path stores a Buffer in info");
  eq(isDirectory.path, "elsewhere", "path reads info.path as a string");
  eq(failure(() => readdirSync(file)).code, "ENOTDIR", "readdir of a file");

  // Copying, renaming, removing, times and access.
  fs.copyFileSync(file, `${dir}/copy.txt`);
  eq(readFileSync(`${dir}/copy.txt`, "utf8"), readFileSync(file, "utf8"), "copyFileSync");
  eq(failure(() => fs.copyFileSync(file, `${dir}/copy.txt`, constants.COPYFILE_EXCL)).code, "EEXIST", "COPYFILE_EXCL");
  fs.renameSync(`${dir}/copy.txt`, `${dir}/moved.txt`);
  fs.utimesSync(`${dir}/moved.txt`, 1000, new Date(2000_000));
  eq(statSync(`${dir}/moved.txt`).mtimeMs, 2000_000, "utimesSync");
  fs.truncateSync(`${dir}/moved.txt`, 2);
  eq(readFileSync(`${dir}/moved.txt`, "utf8"), "h\ufffd", "truncateSync");
  fs.accessSync(`${dir}/moved.txt`, constants.R_OK | constants.W_OK);
  eq(failure(() => fs.accessSync(`${dir}/missing`)).syscall, "access", "accessSync");
  fs.unlinkSync(`${dir}/moved.txt`);
  rmSync(`${dir}/missing`, { force: true });
  eq(existsSync(`${dir}/moved.txt`), false, "unlinkSync");
  eq(fs.realpathSync(`${dir}/a/b/..`), fs.realpathSync(`${dir}/a`), "realpathSync");
  eq(fs.realpathSync.native(dir), fs.realpathSync(dir), "realpathSync.native");
  if (!wasm) {
    fs.symlinkSync(file, `${dir}/link`);
    eq(fs.lstatSync(`${dir}/link`).isSymbolicLink(), true, "lstat of a symlink");
    eq(fs.readlinkSync(`${dir}/link`), file, "readlinkSync");
    eq(fs.realpathSync(`${dir}/link`), fs.realpathSync(file), "realpath follows symlinks");
  }

  // File descriptors.
  const fd = openSync(`${dir}/fd.txt`, "w+");
  eq(fd >= 3, true, "descriptors start at 3");
  eq(writeSync(fd, "abcdef"), 6, "writeSync of a string");
  eq(writeSync(fd, Buffer.from("XY"), 0, 2, 1), 2, "positional writeSync");
  const buffer = Buffer.alloc(4);
  eq(readSync(fd, buffer, 0, 4, 0), 4, "positional readSync");
  eq(buffer.toString(), "aXYd", "positional writes keep the file position");
  eq(fs.fstatSync(fd).size, 6, "fstatSync");
  fs.ftruncateSync(fd, 3);
  eq(readSync(fd, buffer, { position: 0 }), 3, "readSync with options and ftruncateSync");
  const window = Buffer.alloc(6, ".");
  eq(readSync(fd, window, 2, 2, 1), 2, "readSync into an offset of the buffer");
  eq(window.toString(), "..XY..", "readSync writes only the bytes read");
  eq(writeSync(fd, new Uint8Array([0x41, 0x42, 0x43]), 1, 1, 0), 1, "writeSync of a slice");
  eq(readFileSync(`${dir}/fd.txt`, "latin1"), "BXY", "writeSync writes only the slice");
  closeSync(fd);
  eq(failure(() => closeSync(fd)).code, "EBADF", "closing twice");
  eq(failure(() => readSync(fd, buffer)).syscall, "read", "reading a closed descriptor");

  // Callbacks.
  const callback = (run) => new Promise((resolve) => run((...args) => resolve(args)));
  deepEq(await callback((done) => fs.readFile(file, "utf8", done)), [null, "héllo worldx"], "readFile with a callback");
  deepEq(await callback((done) => fs.stat(`${dir}/missing`, { throwIfNoEntry: false }, done)), [null, undefined], "stat with throwIfNoEntry");
  deepEq(await callback((done) => fs.exists(file, done)), [true], "exists passes no error");
  const [error] = await callback((done) => fs.readFile(`${dir}/missing`, done));
  deepEq([error.code, error.path], ["ENOENT", `${dir}/missing`], "callback errors");
  const [openError, callbackFd] = await callback((done) => fs.open(`${dir}/cb.txt`, "w+", done));
  eq(openError, null, "open with a callback");
  const written = await callback((done) => fs.write(callbackFd, Buffer.from("data"), 0, 4, null, done));
  deepEq([written[0], written[1], written[2].toString()], [null, 4, "data"], "write passes the count and buffer");
  const read = await callback((done) => fs.read(callbackFd, Buffer.alloc(4), 0, 4, 0, done));
  deepEq([read[0], read[1], read[2].toString()], [null, 4, "data"], "read passes the count and buffer");
  deepEq(await callback((done) => fs.close(callbackFd, done)), [null], "close with a callback");
  const noCallbackFd = openSync(file, "r");
  eq(fs.close(noCallbackFd), undefined, "close without a callback");
  throws(() => fs.close("x"), "ERR_INVALID_ARG_TYPE", "close without a callback validates the descriptor");
  throws(() => fs.close(noCallbackFd, null), "ERR_INVALID_ARG_TYPE", "close with a callback that isn't a function");
  await new Promise((resolve) => setTimeout(resolve, 50));
  eq(failure(() => fs.fstatSync(noCallbackFd)).code, "EBADF", "close without a callback closes the descriptor");
  throws(() => fs.readFile(file), "ERR_INVALID_ARG_TYPE", "callback functions need a callback");

  // Descriptors from callback opens, with callback and synchronous functions. On wasm, these
  // are asynchronous files that the synchronous functions block on.
  const [, cbFd] = await callback((done) => fs.open(`${dir}/cb.txt`, "r+", done));
  eq(writeSync(cbFd, "ab"), 2, "writeSync to a callback descriptor");
  await callback((done) => fs.write(cbFd, "cd", null, "utf8", done));
  const sequential = Buffer.alloc(8);
  deepEq((await callback((done) => fs.read(cbFd, sequential, 0, 8, null, done))).slice(0, 2), [null, 0], "writes advance the position");
  eq(readSync(cbFd, sequential, 0, 8, 0), 4, "readSync from a callback descriptor");
  eq(sequential.toString("utf8", 0, 4), "abcd", "positional reads");
  const [, readerFd] = await callback((done) => fs.open(`${dir}/cb.txt`, done));
  const parts = [];
  for (let i = 0; i < 3; i++) {
    const [, count, chunk] = await callback((done) => fs.read(readerFd, Buffer.alloc(3), 0, 3, null, done));
    parts.push(chunk.toString("utf8", 0, count));
  }
  deepEq(parts, ["abc", "d", ""], "reads advance the position");
  deepEq(await callback((done) => fs.close(readerFd, done)), [null], "close of a callback descriptor");
  eq(fs.fstatSync(cbFd).size, 4, "fstatSync of a callback descriptor");
  deepEq(await callback((done) => fs.ftruncate(cbFd, 1, done)), [null], "ftruncate with a callback");
  deepEq(await callback((done) => fs.fsync(cbFd, done)), [null], "fsync with a callback");
  deepEq(await callback((done) => fs.fdatasync(cbFd, done)), [null], "fdatasync with a callback");
  deepEq(await callback((done) => fs.futimes(cbFd, 1000, 3000, done)), [null], "futimes with a callback");
  const [, cbStats] = await callback((done) => fs.fstat(cbFd, done));
  deepEq([cbStats.size, cbStats.mtimeMs], [1, 3000_000], "fstat with a callback");
  fs.ftruncateSync(cbFd, 0);
  deepEq(await callback((done) => fs.readFile(cbFd, done)), [null, Buffer.alloc(0)], "readFile of a descriptor at its end");
  closeSync(cbFd);
  eq(failure(() => fs.fstatSync(cbFd)).code, "EBADF", "closeSync of a callback descriptor");
  await callback((done) => fs.appendFile(`${dir}/cb.txt`, "appended", done));
  deepEq(await callback((done) => fs.truncate(`${dir}/cb.txt`, 3, done)), [null], "truncate with a callback");
  eq(readFileSync(`${dir}/cb.txt`, "utf8"), "app", "appendFile and truncate with callbacks");
  deepEq(await callback((done) => fs.utimes(`${dir}/cb.txt`, 1000, 4000, done)), [null], "utimes with a callback");
  eq(statSync(`${dir}/cb.txt`).mtimeMs, 4000_000, "utimes sets the time");

  // The callback and promise functions report what the synchronous functions report.
  const rejection = (promise) =>
    promise.then(
      () => {
        throw new Error("expected a rejection");
      },
      (error) => error,
    );
  const shape = (error) => [error.message, error.code, error.errno, error.syscall, error.path];
  const parity = async (name, sync, promised) => deepEq(shape(await rejection(promised())), shape(failure(sync)), name);
  await parity("stat of a missing file", () => statSync(`${dir}/missing`), () => fsp.stat(`${dir}/missing`));
  await parity("lstat through a file", () => fs.lstatSync(`${file}/x`), () => fsp.lstat(`${file}/x`));
  await parity("stat through a file", () => statSync(`${file}/x`), () => fsp.stat(`${file}/x`));
  await parity("readFile of a directory", () => readFileSync(dir), () => fsp.readFile(dir));
  await parity("readFile of a missing file", () => readFileSync(`${dir}/missing`), () => fsp.readFile(`${dir}/missing`));
  await parity("open with wx", () => openSync(file, "wx"), () => fsp.open(file, "wx"));
  await parity("readdir of a file", () => readdirSync(file), () => fsp.readdir(file));
  await parity("readdir of a missing directory", () => readdirSync(`${dir}/missing`), () => fsp.readdir(`${dir}/missing`));
  await parity("access of a missing file", () => fs.accessSync(`${dir}/missing`), () => fsp.access(`${dir}/missing`));
  await parity("writeFile in a missing directory", () => writeFileSync(`${dir}/missing/x`, "a"), () => fsp.writeFile(`${dir}/missing/x`, "a"));
  await parity("truncate of a missing file", () => fs.truncateSync(`${dir}/missing`), () => fsp.truncate(`${dir}/missing`));
  await parity("utimes of a missing file", () => fs.utimesSync(`${dir}/missing`, 1, 1), () => fsp.utimes(`${dir}/missing`, 1, 1));
  const syncReadOnly = openSync(file, "r");
  const asyncReadOnly = await fsp.open(file, "r");
  await parity("write to a read-only descriptor", () => writeSync(syncReadOnly, "x"), () => asyncReadOnly.write("x"));
  closeSync(syncReadOnly);
  await asyncReadOnly.close();
  const syncWriteOnly = openSync(`${dir}/cb.txt`, "a");
  const asyncWriteOnly = await fsp.open(`${dir}/cb.txt`, "a");
  await parity("read from a write-only descriptor", () => readSync(syncWriteOnly, Buffer.alloc(1)), () => asyncWriteOnly.read(Buffer.alloc(1)));
  closeSync(syncWriteOnly);
  await asyncWriteOnly.close();
  const statFields = (stats) => [stats.size, stats.mode, stats.nlink, stats.ino, stats.dev, stats.blocks, stats.atimeMs, stats.mtimeMs, stats.ctimeMs, stats.birthtimeMs];
  deepEq(statFields(await fsp.stat(file)), statFields(statSync(file)), "promise stat matches statSync");
  deepEq(statFields(await fsp.lstat(dir)), statFields(fs.lstatSync(dir)), "promise lstat matches lstatSync");
  mkdirSync(`${dir}/sub/deeper`, { recursive: true });
  writeFileSync(`${dir}/sub/deeper/leaf.txt`, "");
  deepEq(await fsp.readdir(dir, { recursive: true }), readdirSync(dir, { recursive: true }), "promise readdir matches readdirSync");
  const kinds = (entries) => entries.map((entry) => [entry.name, entry.isFile(), entry.isDirectory(), entry.parentPath]);
  deepEq(kinds(await fsp.readdir(dir, { withFileTypes: true })), kinds(readdirSync(dir, { withFileTypes: true })), "promise Dirents match");
  deepEq(await callback((done) => fs.exists(`${dir}/missing`, done)), [false], "exists of a missing file");
  rmSync(`${dir}/sub`, { recursive: true });
  if (wasm) {
    // The runner preopens the working directory as `/cwd` and as `.`, and relative paths resolve
    // against `/`, which the `.` preopen contains.
    const manifest = readFileSync("/cwd/Cargo.toml", "utf8");
    eq(await fsp.readFile("Cargo.toml", "utf8"), manifest, "relative paths use the . preopen");
    eq(await fsp.readFile("./Cargo.toml", "utf8"), manifest, "a leading ./ is dropped");
    eq(await fsp.readFile("/Cargo.toml", "utf8"), manifest, "absolute paths use the . preopen");
    eq(await fsp.readFile("/cwd/Cargo.toml", "utf8"), manifest, "/cwd paths use the /cwd preopen");
    eq((await fsp.stat("/cwd")).isDirectory(), true, "a preopen itself");
    await parity("an escaping path", () => statSync("/cwd/../x"), () => fsp.stat("/cwd/../x"));
  }

  // Promises.
  eq(fsp.readFile, promises.readFile, "fs.promises and node:fs/promises share functions");
  await fsp.writeFile(`${dir}/promise.txt`, "promised");
  eq(await fsp.readFile(`${dir}/promise.txt`, "utf8"), "promised", "promise readFile and writeFile");
  eq((await fsp.readFile(123.5).catch((error) => error)).code, "ERR_INVALID_ARG_TYPE", "argument errors reject");
  const handle = await fsp.open(`${dir}/promise.txt`, "r+");
  eq(typeof handle.fd, "number", "FileHandle");
  const { bytesRead, buffer: handleBuffer } = await handle.read(Buffer.alloc(3), 0, 3, 0);
  deepEq([bytesRead, handleBuffer.toString()], [3, "pro"], "FileHandle.read");
  eq((await handle.write("P", 0)).bytesWritten, 1, "FileHandle.write");
  eq(await handle.readFile("utf8"), "Promised", "positional reads and writes keep the position");
  eq((await handle.stat()).size, 8, "FileHandle.stat");
  eq(await fsp.readFile(handle, "utf8"), "", "readFile of a FileHandle");
  await handle.close();
  eq(handle.fd, -1, "close resets the descriptor");
  eq(await fsp.readFile(`${dir}/promise.txt`, "utf8"), "Promised", "FileHandle writes");

  // The promise API writes the chunks of an iterable that isn't a string or a view one by one.
  {
    const file = `${dir}/chunks.txt`;
    await fsp.writeFile(file, ["a", Buffer.from("b"), new Uint8Array([99]), ""]);
    eq(await fsp.readFile(file, "utf8"), "abc", "writeFile of an array");
    async function* chunks() {
      yield "d";
      await new Promise((resolve) => setTimeout(resolve, 1));
      yield "é";
    }
    await fsp.appendFile(file, chunks(), "latin1");
    deepEq([...(await fsp.readFile(file))], [97, 98, 99, 100, 0xe9], "appendFile of an async iterable in latin1");
    await fsp.writeFile(file, [[100, 101]]);
    eq(await fsp.readFile(file, "utf8"), "de", "chunks that aren't strings or views go through Buffer.from");
    eq((await fsp.writeFile(file, [5]).catch((error) => error)).code, "ERR_INVALID_ARG_TYPE", "Buffer.from's errors reject");
    const failing = {
      returned: false,
      [Symbol.iterator]() {
        return { next: () => ({ value: 5, done: false }), return: () => ((failing.returned = true), {}) };
      },
    };
    await fsp.writeFile(file, failing).catch(() => {});
    eq(failing.returned, true, "a failed chunk closes the iterator");
    const fileHandle = await fsp.open(file, "w");
    try {
      await fileHandle.writeFile(new Set(["x", "y"]));
      await fileHandle.appendFile(["z"]);
    } finally {
      await fileHandle.close();
    }
    eq(await fsp.readFile(file, "utf8"), "xyz", "FileHandle.writeFile and appendFile of iterables");
    const controller = new AbortController();
    const aborting = {
      *[Symbol.iterator]() {
        yield "1";
        controller.abort();
        yield "2";
      },
    };
    eq((await fsp.writeFile(file, aborting, { signal: controller.signal }).catch((error) => error)).name, "AbortError", "the signal is checked between chunks");
    eq(await fsp.readFile(file, "utf8"), "1", "an aborted write keeps the chunks written");
    throws(() => writeFileSync(file, ["a"]), "ERR_INVALID_ARG_TYPE", "writeFileSync takes no iterables");
  }

  // A FileHandle's streams reference its descriptor and end when it closes, so a closed
  // handle's stream can't write to a file that reuses the descriptor.
  const streamed = await fsp.open(`${dir}/streamed.txt`, "w");
  const handleStream = streamed.createWriteStream();
  const handleEvents = [];
  for (const event of ["finish", "close", "error"]) {
    handleStream.on(event, (error) => handleEvents.push(`${event} ${error?.code ?? ""}`));
  }
  await new Promise((resolve) => handleStream.write("first", resolve));
  const closing = streamed.close();
  deepEq(
    [streamed.fd >= 0, handleStream.writableEnded, streamed.close() === closing],
    [true, true, true],
    "a FileHandle closed under a stream keeps its descriptor until the stream closes",
  );
  await closing;
  writeFileSync(`${dir}/other.txt`, "original");
  const other = await fsp.open(`${dir}/other.txt`, "r+");
  const late = await new Promise((resolve) => handleStream.write("CLOBBER", resolve));
  await other.close();
  deepEq(
    [...handleEvents, late?.code],
    ["finish ", "close ", "ERR_STREAM_WRITE_AFTER_END"],
    "a write after the FileHandle closed",
  );
  deepEq(
    [streamed.fd, readFileSync(`${dir}/streamed.txt`, "utf8"), readFileSync(`${dir}/other.txt`, "utf8")],
    [-1, "first", "original"],
    "a stream of a closed FileHandle doesn't write to another file",
  );
  const reading = await fsp.open(`${dir}/streamed.txt`, "r");
  const readEvents = [];
  const handleReader = reading.createReadStream();
  for (const event of ["end", "close", "error"]) {
    handleReader.on(event, (error) => readEvents.push(`${event} ${error?.code ?? ""}`));
  }
  await reading.close();
  deepEq([readEvents, handleReader.destroyed], [["close "], true], "closing a FileHandle destroys its read stream");
  const destroyedHandle = await fsp.open(`${dir}/streamed.txt`, "r+");
  const destroyedStream = destroyedHandle.createWriteStream();
  destroyedStream.destroy();
  await new Promise((resolve) => destroyedStream.on("close", resolve));
  eq(destroyedHandle.fd, -1, "destroying a FileHandle's stream closes the handle");
  await fsp.rm(`${dir}/a`, { recursive: true });
  eq(existsSync(`${dir}/a`), false, "promise rm");

  // Copying directory trees.
  mkdirSync(`${dir}/tree/sub`, { recursive: true });
  writeFileSync(`${dir}/tree/one.txt`, "1");
  writeFileSync(`${dir}/tree/sub/two.txt`, "2");
  fs.cpSync(`${dir}/tree`, `${dir}/copied`, { recursive: true });
  eq(readFileSync(`${dir}/copied/sub/two.txt`, "utf8"), "2", "cpSync copies directories");
  const seen = [];
  const keep = (src) => {
    seen.push(src.slice(dir.length));
    return !src.endsWith("two.txt");
  };
  fs.cpSync(`${dir}/tree`, `${dir}/filtered`, { recursive: true, filter: keep });
  deepEq([existsSync(`${dir}/filtered/one.txt`), existsSync(`${dir}/filtered/sub/two.txt`)], [true, false], "cpSync filter");
  deepEq(sorted(seen), ["/tree", "/tree/one.txt", "/tree/sub", "/tree/sub/two.txt"], "cpSync calls filter on each entry");
  const deep = `${dir}/deep/${"d/".repeat(200)}`;
  eq(mkdirSync(deep, { recursive: true }), `${dir}/deep`, "recursive mkdir of 200 levels");
  writeFileSync(`${deep}leaf.txt`, "leaf");
  fs.cpSync(`${dir}/deep`, `${dir}/deep-copy`, { recursive: true });
  eq(readFileSync(`${dir}/deep-copy/${"d/".repeat(200)}leaf.txt`, "utf8"), "leaf", "cpSync of 200 levels");
  fs.cpSync(`${dir}/deep`, `${dir}/deep-filtered`, { recursive: true, filter: () => true });
  eq(readFileSync(`${dir}/deep-filtered/${"d/".repeat(200)}leaf.txt`, "utf8"), "leaf", "cpSync of 200 levels with a filter");
  const notRecursive = failure(() => fs.cpSync(`${dir}/tree`, `${dir}/x`));
  deepEq([notRecursive.name, notRecursive.code], ["Error", "ERR_FS_EISDIR"], "cpSync of a directory without recursive");
  const exists = failure(() => fs.cpSync(`${dir}/tree/one.txt`, `${dir}/copied/one.txt`, { force: false, errorOnExist: true }));
  deepEq([exists.name, exists.code, exists.errno, exists.syscall], ["SystemError", "ERR_FS_CP_EEXIST", 17, "cp"], "errorOnExist");
  throws(() => fs.cpSync("a", "b", { filter: async () => true }), "ERR_INVALID_RETURN_VALUE", "cpSync filters can't be async");
  throws(() => fs.cpSync("a", "b", { dereference: true, verbatimSymlinks: true }), "ERR_INCOMPATIBLE_OPTION_PAIR", "incompatible options");
  throws(() => fs.cpSync("a", "b", { mode: 8 }), "ERR_OUT_OF_RANGE", "the mode option");
  await fsp.cp(`${dir}/tree`, `${dir}/promised`, { recursive: true, filter: async (src) => !src.endsWith("one.txt") });
  deepEq([existsSync(`${dir}/promised/one.txt`), readFileSync(`${dir}/promised/sub/two.txt`, "utf8")], [false, "2"], "fs.promises.cp with an async filter");
  const self = await fsp.cp(`${dir}/tree`, `${dir}/tree/sub/self`, { recursive: true }).catch((error) => error);
  deepEq([self.name, self.code, self.errno, self.path], ["SystemError", "ERR_FS_CP_EINVAL", 22, `${dir}/tree/sub/self`], "copying a directory into itself");
  eq((await fsp.cp("a", "b", { recursive: 1 }).catch((error) => error)).code, "ERR_INVALID_ARG_TYPE", "cp option errors reject");
  deepEq(await callback((done) => fs.cp(`${dir}/tree/one.txt`, `${dir}/cb/one.txt`, done)), [null, undefined], "cp with a callback");
  eq(readFileSync(`${dir}/cb/one.txt`, "utf8"), "1", "cp creates the destination's parent");
  throws(() => fs.cp("a", "b", {}), "ERR_INVALID_ARG_TYPE", "cp needs a callback");

  // Streams.
  eq(fs.FileReadStream === fs.ReadStream && fs.FileWriteStream === fs.WriteStream, true, "stream aliases");
  {
    const reader = createReadStream(file, { start: 1, end: 2 });
    const fields = ["fd", "path", "flags", "mode", "start", "end", "pos", "bytesRead"];
    deepEq(Object.keys(reader).slice(0, 8), fields, "own properties of a ReadStream");
    deepEq(fields.map((field) => reader[field]), [null, file, "r", 0o666, 1, 2, 1, 0], "their values");
    await reader.toArray();
    deepEq([reader.fd, reader.pos, reader.bytesRead], [null, 3, 2], "their values after reading");
    const writer = createWriteStream(Buffer.from(`${dir}/fields.txt`));
    eq(Object.keys(writer).slice(0, 8).join(), "fd,path,flags,mode,flush,start,pos,bytesWritten", "own properties of a WriteStream");
    eq(Buffer.isBuffer(writer.path), true, "a Buffer path of a stream stays a Buffer");
    await new Promise((resolve) => writer.end("four", resolve));
    eq(writer.bytesWritten, 4, "bytesWritten");
    const descriptor = openSync(file);
    const unnamed = createReadStream(null, { fd: descriptor });
    eq(Object.hasOwn(unnamed, "path") || unnamed.fd !== descriptor, false, "a ReadStream of a descriptor");
    await unnamed.toArray();
  }
  const out = createWriteStream(`${dir}/stream.txt`);
  const events = [];
  out.on("open", (opened) => events.push(typeof opened));
  out.on("ready", () => events.push("ready"));
  eq(out.pending, true, "pending before open");
  out.write("hello ");
  out.end("streams");
  await new Promise((resolve) => out.on("close", resolve));
  deepEq(events, ["number", "ready"], "open and ready");
  eq(out.bytesWritten, 13, "bytesWritten");
  const chunks = [];
  const input = createReadStream(`${dir}/stream.txt`, { start: 2, end: 8, highWaterMark: 4, encoding: "utf8" });
  for await (const chunk of input) chunks.push(chunk);
  deepEq(chunks, ["llo ", "str"], "ReadStream with start, end and highWaterMark");
  eq(input.bytesRead, 7, "bytesRead");
  // Assigned fields change what the streams do, as in Node.js.
  const moved = createReadStream(`${dir}/stream.txt`, { highWaterMark: 4 });
  moved.on("open", () => Object.assign(moved, { pos: 6, bytesRead: 100 }));
  const movedChunks = [];
  for await (const chunk of moved) movedChunks.push(chunk);
  deepEq([Buffer.concat(movedChunks).toString(), moved.bytesRead, moved.pos], ["streams", 107, 13], "assigning pos and bytesRead");
  const extended = createReadStream(`${dir}/stream.txt`, { start: 0, end: 1 });
  extended.on("open", () => { extended.end = 4; });
  const extendedChunks = [];
  for await (const chunk of extended) extendedChunks.push(chunk);
  eq(Buffer.concat(extendedChunks).toString(), "hello", "assigning end");
  const positioned = createWriteStream(`${dir}/positioned.txt`, { start: 0 });
  await new Promise((resolve) => positioned.on("open", resolve));
  positioned.pos = 2;
  positioned.end("X");
  await new Promise((resolve) => positioned.on("close", resolve));
  eq(readFileSync(`${dir}/positioned.txt`, "latin1"), "\0\0X", "assigning a WriteStream's pos");
  const repositioned = createReadStream(`${dir}/stream.txt`, { start: 0 });
  repositioned.on("open", () => { repositioned.pos = null; });
  const repositionedChunks = [];
  for await (const chunk of repositioned) repositionedChunks.push(chunk);
  eq(Buffer.concat(repositionedChunks).toString(), "hello streams", "a ReadStream whose pos is set to null reads on");
  const misplaced = createReadStream(`${dir}/stream.txt`, { start: 0 });
  misplaced.on("open", () => { misplaced.pos = "x"; });
  misplaced.resume();
  eq((await new Promise((resolve) => misplaced.on("error", resolve))).code, "ERR_OUT_OF_RANGE", "a ReadStream whose pos is set to a string errors");

  // graceful-fs replaces `open` with one that opens the file and assigns `fd`.
  function GracefulReadStream(...args) {
    fs.ReadStream.call(this, ...args);
  }
  Object.setPrototypeOf(GracefulReadStream.prototype, fs.ReadStream.prototype);
  GracefulReadStream.prototype.open = function () {
    fs.open(this.path, this.flags, this.mode, (error, fd) => {
      if (error) {
        this.destroy();
        this.emit("error", error);
      } else {
        this.fd = fd;
        this.emit("open", fd);
        this.read();
      }
    });
  };
  function GracefulWriteStream(...args) {
    fs.WriteStream.call(this, ...args);
  }
  Object.setPrototypeOf(GracefulWriteStream.prototype, fs.WriteStream.prototype);
  GracefulWriteStream.prototype.open = function () {
    fs.open(this.path, this.flags, this.mode, (error, fd) => {
      if (error) {
        this.destroy();
        this.emit("error", error);
      } else {
        this.fd = fd;
        this.emit("open", fd);
      }
    });
  };
  const gracefulOut = new GracefulWriteStream(`${dir}/graceful.txt`);
  gracefulOut.write("graceful ");
  gracefulOut.end("streams");
  await new Promise((resolve) => gracefulOut.on("close", resolve));
  eq(gracefulOut.bytesWritten, 16, "a WriteStream with a replaced open writes");
  const gracefulIn = new GracefulReadStream(`${dir}/graceful.txt`, { highWaterMark: 5 });
  const gracefulEvents = [];
  gracefulIn.on("open", (fd) => gracefulEvents.push(fd === gracefulIn.fd));
  gracefulIn.on("ready", () => gracefulEvents.push("ready"));
  const gracefulChunks = [];
  for await (const chunk of gracefulIn) gracefulChunks.push(chunk.toString());
  deepEq(gracefulChunks, ["grace", "ful s", "tream", "s"], "a ReadStream with a replaced open reads");
  deepEq(gracefulEvents, [true], "a replaced open emits open but not ready");
  const gracefulMissing = new GracefulReadStream(`${dir}/missing.txt`);
  eq((await new Promise((resolve) => gracefulMissing.on("error", resolve))).code, "ENOENT", "a replaced open's error");
  await pipeline(createReadStream(`${dir}/stream.txt`), createWriteStream(`${dir}/piped.txt`));
  eq(readFileSync(`${dir}/piped.txt`, "utf8"), "hello streams", "pipeline between file streams");
  const broken = createReadStream(`${dir}/missing`);
  eq((await new Promise((resolve) => broken.on("error", resolve))).code, "ENOENT", "ReadStream open errors");
  const appended = createWriteStream(`${dir}/stream.txt`, { flags: "a" });
  appended.end("!");
  await new Promise((resolve) => appended.on("finish", resolve));
  eq(readFileSync(`${dir}/stream.txt`, "utf8"), "hello streams!", "WriteStream flags");

  // Watching, which polls.
  const nextChange = (watcher) => new Promise((resolve) => watcher.once("change", (...args) => resolve(args)));
  const watched = `${dir}/watched`;
  mkdirSync(watched);
  const watcher = fs.watch(watched);
  eq(process.getActiveResourcesInfo().includes("FSEventWrap"), true, "watchers are active resources");
  let change = nextChange(watcher);
  writeFileSync(`${watched}/new.txt`, "x");
  deepEq(await change, ["rename", "new.txt"], "a new file is a rename");
  change = nextChange(watcher);
  writeFileSync(`${watched}/new.txt`, "xy");
  deepEq(await change, ["change", "new.txt"], "a modified file is a change");
  change = nextChange(watcher);
  writeFileSync(`${watched}/brief.txt`, "");
  fs.unlinkSync(`${watched}/brief.txt`);
  deepEq(await change, ["rename", null], "a file created and removed between polls has no filename");
  change = nextChange(watcher);
  fs.unlinkSync(`${watched}/new.txt`);
  deepEq(await change, ["rename", "new.txt"], "a removed file is a rename");
  const closed = new Promise((resolve) => watcher.on("close", resolve));
  watcher.close();
  watcher.close();
  await closed;
  eq(watcher._handle, null, "close drops the handle");

  const fileWatcher = fs.watch(`${dir}/stream.txt`, { encoding: "buffer" });
  // The watcher keeps reporting to its own callback after `_handle.onchange` is replaced.
  fileWatcher._handle.onchange = () => {};
  change = nextChange(fileWatcher);
  fs.appendFileSync(`${dir}/stream.txt`, "?");
  const [fileEvent, fileName] = await change;
  deepEq([fileEvent, Buffer.isBuffer(fileName), String(fileName)], ["change", true, "stream.txt"], "watching a file, with Buffer filenames");
  fileWatcher.close();

  const tree = fs.watch(watched, { recursive: true, ignore: ["*.log", /skip/] });
  const treeEvents = [];
  const twoEvents = new Promise((resolve) => tree.on("change", (...args) => treeEvents.push(args) === 2 && resolve()));
  mkdirSync(`${watched}/sub`);
  writeFileSync(`${watched}/sub/inner.txt`, "");
  writeFileSync(`${watched}/sub/noise.log`, "");
  writeFileSync(`${watched}/skip.txt`, "");
  await twoEvents;
  // Wait one more poll, so that events it reports also reach the check below.
  await new Promise((resolve) => setTimeout(resolve, 110));
  tree.close();
  const sep = process.platform === "win32" ? "\\" : "/";
  deepEq(treeEvents, [["rename", "sub"], ["rename", `sub${sep}inner.txt`]], "recursive watching with ignore patterns");
  throws(() => fs.watch(watched, { ignore: "" }), "ERR_INVALID_ARG_VALUE", "empty ignore patterns");
  throws(() => fs.watch(watched, { ignore: new Proxy([""], {}) }), "ERR_INVALID_ARG_VALUE",
    "empty ignore patterns in a proxy of an array");
  throws(() => fs.watch(`${dir}/missing`), "ENOENT", "watching a missing file");
  eq(fs.watch(`${dir}/missing`, { throwIfNoEntry: false })._handle !== null, true, "throwIfNoEntry");

  const ac = new AbortController();
  const iterator = fsp.watch(watched, { signal: ac.signal });
  const first = iterator.next();
  writeFileSync(`${watched}/iterated.txt`, "");
  deepEq((await first).value, { eventType: "rename", filename: "iterated.txt" }, "fsPromises.watch yields changes");
  ac.abort();
  eq((await iterator.next().catch((error) => error)).name, "AbortError", "aborting ends fsPromises.watch");
  deepEq(await iterator.next(), { value: undefined, done: true }, "an ended iterator is done");
  eq((await fsp.watch(watched, { maxQueue: "x" }).next().catch((error) => error)).code, "ERR_INVALID_ARG_TYPE", "fsPromises.watch validates on next()");

  const polled = `${dir}/polled.txt`;
  const statChanges = [];
  const statChanged = new Promise((resolve) =>
    fs.watchFile(polled, { interval: 10 }, (current, previous) => {
      statChanges.push([current.size, previous.size, current.mtimeMs === 0]);
      if (statChanges.length === 2) resolve();
      else writeFileSync(polled, "abc");
    }),
  );
  await statChanged;
  deepEq(statChanges, [[0, 0, true], [3, 0, false]], "watchFile reports zeroed stats for a missing file, then its creation");
  const stopped = fs.watchFile(polled, () => {});
  let stopEvents = 0;
  stopped.on("stop", () => stopEvents++);
  fs.unwatchFile(polled);
  // Calling the handle's `onchange` with a status that isn't a number doesn't abort.
  const called = fs.watchFile(`${dir}/called.txt`, () => {});
  called._handle.onchange("x");
  fs.unwatchFile(`${dir}/called.txt`);
  eq(stopEvents, 0, "stop is emitted later");
  await new Promise((resolve) => setImmediate(resolve));
  eq(stopEvents, 1, "unwatchFile stops the watcher");

  // Argument checks that follow Node.js.
  {
    const file = `${dir}/checks`;
    writeFileSync(file, "hello");
    throws(() => openSync(file, 1.5), "ERR_OUT_OF_RANGE", "a fractional numeric flag");
    throws(() => fs.truncateSync(file, -(2 ** 60)), "ERR_OUT_OF_RANGE", "a length below MIN_SAFE_INTEGER");
    throws(() => mkdirSync(`${dir}/m`, { recursive: 1 }), "ERR_INVALID_ARG_TYPE", "a non-boolean recursive");
    throws(() => readdirSync(dir, { recursive: 1 }), "ERR_INVALID_ARG_TYPE", "a non-boolean readdir recursive");
    throws(() => rmSync(`${dir}/none`, { force: "yes" }), "ERR_INVALID_ARG_TYPE", "a non-boolean force");
    throws(() => rmSync(`${dir}/none`, { force: true, maxRetries: -1 }), "ERR_OUT_OF_RANGE", "a negative maxRetries");
    throws(() => fs.symlinkSync("a", `${dir}/link`, "bogus"), "ERR_INVALID_ARG_VALUE", "an unknown symlink type");
    throws(() => statSync(`${dir}/none`, { throwIfNoEntry: 0 }), "ENOENT", "only false keeps stat from throwing");
    eq(fs.accessSync(file, 0.5), undefined, "access truncates the mode");
    eq(throws(() => fs.accessSync(file, 8), "ERR_OUT_OF_RANGE", "a mode above 7").message, "mode is out of range: >= 0 && <= 7", "access mode message");
    throws(() => fs.accessSync(file, "1"), "ERR_INVALID_ARG_TYPE", "a string mode");
    const fd = openSync(file, "r+");
    try {
      throws(() => writeSync(fd, "abc", null, "hex"), "ERR_INVALID_ARG_VALUE", "odd hex data");
      eq(writeSync(fd, Buffer.from("ab"), 0, 2, -5), 2, "a negative position writes at the current position");
      eq(readSync(fd, Buffer.alloc(4), 0, 1.5, 0), 1, "the read length is truncated");
      eq(throws(() => readSync(fd, Buffer.alloc(4), 0, 5, 0), "ERR_OUT_OF_RANGE", "a long read").message.includes("It must be <= 4"), true, "the read length range");
      eq(throws(() => fs.futimesSync(fd, "x", 1), "ERR_INVALID_ARG_TYPE", "a bad atime").message.includes('"atime"'), true, "futimes names atime");
    } finally {
      closeSync(fd);
    }
    eq(fs.realpathSync(""), process.cwd(), "realpath of the empty path");
    const order = [];
    fs.exists(123, (exists) => order.push(`cb ${exists}`));
    order.push("after");
    deepEq(order, ["cb false", "after"], "exists calls back before returning for an invalid path");
    deepEq(Object.getOwnPropertyNames(fs.Dirent.prototype).filter((name) => name !== "constructor").slice(0, 2), ["isDirectory", "isFile"], "Dirent method order");
    eq(Object.getOwnPropertyDescriptor(fs.Stats.prototype, "atime").enumerable, true, "Stats dates are enumerable");
    if (existsSync("/dev/null")) {
      fs.copyFileSync("/dev/null", `${dir}/null-copy`);
      eq(readFileSync(`${dir}/null-copy`, "utf8"), "", "copying a device copies its reported size");
    }
    const handle = await promises.open(file, "r");
    try {
      eq(Object.getPrototypeOf(await handle.read()), null, "FileHandle read results have no prototype");
    } finally {
      await handle.close();
    }
  }
  // `read`, `write` and the callback functions take their arguments as Node.js's do.
  {
    const file = `${dir}/args`;
    writeFileSync(file, "abcd");
    const fd = openSync(file, "r+");
    try {
      throws(() => fs.read(fd, 4, 0, "utf-8", () => {}), "ERR_INVALID_ARG_TYPE", "read takes no number for a buffer");
      throws(() => fs.read(fd, 4, () => {}), "ERR_INVALID_ARG_TYPE", "read takes no number for options");
      throws(() => readSync(fd, 4), "ERR_INVALID_ARG_TYPE", "readSync takes no number for a buffer");
      throws(() => readSync(fd, Buffer.alloc(4), "4444"), "ERR_INVALID_ARG_TYPE", "readSync takes no string for options");
      throws(() => readSync(fd, Buffer.alloc(4), []), "ERR_INVALID_ARG_TYPE", "readSync takes no array for options");
      eq(readSync(fd, Buffer.alloc(4), { position: 0n }), 4, "readSync with options");
      eq(readSync(fd, Buffer.alloc(4), 0, undefined, 0), 0, "readSync with an undefined length reads no bytes");
      eq(throws(() => fs.write(fd, {}, {}, () => {}), "ERR_INVALID_ARG_TYPE", "write takes no object for data").message.includes("of type string or an instance of Buffer"), true, "write names the data types");
      throws(() => fs.write(fd, Buffer.from("ab"), { length: 3 }, () => {}), "ERR_OUT_OF_RANGE", "a write past the buffer");
      eq(throws(() => fs.fchown(fd, 1, Infinity), "ERR_OUT_OF_RANGE", "fchown validates gid before the callback").message.includes('"gid"'), true, "fchown names gid");
      eq(throws(() => fs.ftruncate(fd, ""), "ERR_INVALID_ARG_TYPE", "ftruncate validates len before the callback").message.includes('"len"'), true, "ftruncate names len");
      eq(throws(() => fs.stat(file, "x"), "ERR_INVALID_ARG_TYPE", "stat takes no string as a callback").message.endsWith("Received undefined"), true, "stat's callback is its third argument");
      const written = await new Promise((resolve) => fs.write(fd, "\ud800", 0, (error, count, data) => resolve(data)));
      eq(written, "\ud800", "write passes the string it wrote to the callback");
    } finally {
      closeSync(fd);
    }
    eq(readSync(fd, Buffer.alloc(4), 0, 0, null), 0, "a read of no bytes doesn't use the descriptor");
    eq(fs.realpathSync.native === fs.realpathSync, false, "realpathSync.native is a function of its own");
    eq(throws(() => fs.realpathSync.native(`${dir}/none`), "ENOENT", "realpathSync.native of a missing path").syscall, "realpath", "realpathSync.native reports realpath(3)'s error");
    throws(() => createReadStream(file, 123), "ERR_INVALID_ARG_TYPE", "a number as stream options");
    throws(() => createWriteStream(file, { encoding: "bogus" }), "ERR_INVALID_ARG_VALUE", "an unknown stream encoding");
    throws(() => createReadStream(null, { windowsHandle: 1n, fd: 2 }), "ERR_INCOMPATIBLE_OPTION_PAIR", "windowsHandle with fd");
    throws(() => createReadStream(null, { fd: "3" }), "ERR_INVALID_ARG_TYPE", "a string as options.fd");
    const inherited = createReadStream(file, { __proto__: { start: 1, end: 2 } });
    eq(`${inherited.start} ${inherited.end}`, "1 2", "file streams take inherited options");
    inherited.destroy();
    const unclosed = createReadStream(file, { __proto__: { autoClose: false } });
    eq(unclosed.autoClose, false, "autoClose reads the stream's autoDestroy");
    unclosed.autoClose = true;
    eq(unclosed._readableState.autoDestroy, true, "autoClose sets the stream's autoDestroy");
    unclosed.destroy();
    throws(() => fs.WriteStream.prototype.autoClose, "ERR_INVALID_THIS", "autoClose of a prototype");
    const large = `${dir}/large`;
    writeFileSync(large, "");
    fs.truncateSync(large, 2 ** 31);
    eq(throws(() => readFileSync(large), "ERR_FS_FILE_TOO_LARGE", "a file above 2 GiB").name, "RangeError", "ERR_FS_FILE_TOO_LARGE is a RangeError");
    rmSync(large);
    existsSync();
    new fs.Stats();
    mkdirSync(`${dir}/rmdir`);
    fs.rmdirSync(`${dir}/rmdir`, { recursive: true });
    await new Promise((resolve) => setImmediate(resolve));
    deepEq(["DEP0147", "DEP0180", "DEP0187"].filter((code) => warnings.includes(code)), ["DEP0147", "DEP0180", "DEP0187"], "deprecated uses warn");
  }
  // File streams.
  {
    const unclosed = createReadStream(null, { fd: 13337, autoClose: false }).resume();
    eq((await new Promise((resolve) => unclosed.on("error", resolve))).code, "EBADF", "a failed read of a ReadStream without autoClose");
    deepEq([unclosed.destroyed, unclosed.fd], [false, 13337], "a ReadStream without autoClose stays open after a failed read");

    // The streams call the functions of the `fs` option, or else of the `node:fs` module.
    const calls = [];
    const counted = (name, fn) => (...args) => (calls.push(name), fn(...args));
    let eagain = true;
    const out = createWriteStream(`${dir}/fs-option.txt`, {
      flush: true,
      fs: {
        open: counted("open", fs.open),
        write: counted("write", (...args) => {
          if (!eagain) return fs.write(...args);
          eagain = false;
          args.at(-1)(Object.assign(new Error(), { code: "EAGAIN" }), 0, args[1]);
        }),
        writev: counted("writev", fs.writev),
        fsync: counted("fsync", fs.fsync),
        close: counted("close", fs.close),
      },
    });
    await new Promise((resolve) => out.on("open", resolve));
    out.write("a");
    out.write("b");
    out.end("c");
    await new Promise((resolve) => out.on("close", resolve));
    deepEq(calls, ["open", "write", "write", "writev", "fsync", "close"], "a WriteStream uses the fs option, retries EAGAIN and flushes");
    eq(readFileSync(`${dir}/fs-option.txt`, "utf8"), "abc", "a WriteStream with the fs option writes");
    eq(out.bytesWritten, 3, "bytesWritten counts the writes of the fs option");
    calls.length = 0;
    const { open: realOpen, read: realRead } = fs;
    fs.open = counted("open", realOpen);
    fs.read = counted("read", realRead);
    try {
      const chunks = [];
      for await (const chunk of createReadStream(`${dir}/fs-option.txt`)) chunks.push(String(chunk));
      deepEq([chunks.join(""), calls], ["abc", ["open", "read", "read"]], "a ReadStream calls the functions of node:fs");
    } finally {
      fs.open = realOpen;
      fs.read = realRead;
    }
    eq(throws(() => createReadStream(file, { fs: { ...fs, read: null } }), "ERR_INVALID_ARG_TYPE", "a missing fs.read").message,
      'The "options.fs.read" property must be of type function. Received null', "the fs option names the missing function");
    throws(() => createWriteStream(file, { fs: { ...fs, write: null, writev: null } }), "ERR_INVALID_ARG_TYPE", "a missing fs.write and fs.writev");
    throws(() => createWriteStream(file, { flush: 1 }), "ERR_INVALID_ARG_TYPE", "a non-boolean flush");
    const handle = await fsp.open(`${dir}/fs-option.txt`, "r");
    let handleReads = 0;
    const { read: handleRead } = handle;
    handle.read = function (...args) {
      handleReads++;
      return handleRead.apply(this, args);
    };
    const handleChunks = [];
    for await (const chunk of handle.createReadStream()) handleChunks.push(String(chunk));
    deepEq([handleChunks.join(""), handleReads], ["abc", 2], "a ReadStream of a FileHandle calls the handle's read");
    const writevOnly = createWriteStream(`${dir}/writev-only.txt`, { fs: { ...fs, write: undefined } });
    eq(writevOnly._write, null, "a WriteStream without fs.write has no _write");
    writevOnly.destroy();
  }
  // Directories opened with opendir.
  {
    const tree = `${dir}/opened`;
    mkdirSync(`${tree}/sub`, { recursive: true });
    writeFileSync(`${tree}/a.txt`, "");
    writeFileSync(`${tree}/sub/b.txt`, "");
    const opened = fs.opendirSync(tree);
    eq(opened instanceof fs.Dir && opened.path === tree, true, "opendirSync makes a Dir");
    const first = opened.readSync();
    deepEq([first instanceof fs.Dirent, first.name, first.parentPath], [true, "a.txt", tree], "Dir.readSync");
    eq(opened.readSync().isDirectory(), true, "Dir entries have types");
    eq(opened.readSync(), null, "Dir.readSync returns null at the end");
    opened.closeSync();
    throws(() => opened.readSync(), "ERR_DIR_CLOSED", "a closed Dir");
    throws(() => fs.Dir.prototype.path, "ERR_INVALID_THIS", "Dir.prototype.path");
    throws(() => fs.opendirSync(tree, { bufferSize: 0 }), "ERR_OUT_OF_RANGE", "a bufferSize of 0");
    throws(() => fs.opendirSync(`${tree}/a.txt`), "ENOTDIR", "opendir of a file");
    throws(() => fs.opendir(tree), "ERR_INVALID_ARG_TYPE", "opendir without a callback");
    const names = [];
    for await (const entry of await fsp.opendir(tree, { recursive: true, bufferSize: 1 })) names.push(`${entry.parentPath.slice(tree.length)}/${entry.name}`);
    deepEq(names, ["/a.txt", "/sub", "/sub/b.txt"], "a recursive Dir reads the subdirectories");
    const broken = await fsp.opendir(tree);
    for await (const entry of broken) break;
    eq((await broken.read().catch((error) => error)).code, "ERR_DIR_CLOSED", "leaving the iteration closes the Dir");
    const concurrent = await fsp.opendir(tree);
    const pending = concurrent.read();
    throws(() => concurrent.readSync(), "ERR_DIR_CONCURRENT_OPERATION", "readSync during a read");
    const both = await Promise.all([pending, concurrent.read(), concurrent.read()]);
    deepEq(both.map((entry) => entry?.name ?? null), ["a.txt", "sub", null], "concurrent reads run in order");
    const order = [];
    const read = await new Promise((resolve) => fs.opendir(tree, (error, dir) => {
      dir.read((error, entry) => {
        order.push(entry.name);
        dir.close((error) => resolve(error));
      });
      order.push("after");
    }));
    deepEq([read, order], [null, ["after", "a.txt"]], "Dir.read and Dir.close with callbacks");
  }
  // Filesystem statistics, and the owner and mode of symlinks.
  {
    if (wasm) {
      throws(() => fs.statfsSync(dir), "ENOSYS", "statfsSync on wasm");
    } else {
      const stats = fs.statfsSync(dir);
      deepEq([stats.constructor.name, Object.keys(stats)], ["StatFs", ["type", "bsize", "frsize", "blocks", "bfree", "bavail", "files", "ffree"]], "statfsSync");
      eq(typeof fs.statfsSync(dir, { bigint: true }).blocks, "bigint", "statfsSync with bigint");
      eq((await new Promise((resolve) => fs.statfs(dir, (error, stats) => resolve(stats)))).bsize > 0, true, "statfs");
      eq(typeof (await fsp.statfs(dir)).ffree, "number", "fsPromises.statfs");
    }
    throws(() => fs.statfsSync(1), "ERR_INVALID_ARG_TYPE", "statfsSync of a number");
    throws(() => fs.statfs(dir), "ERR_INVALID_ARG_TYPE", "statfs without a callback");
    const link = `${dir}/owned-link`;
    if (!wasm) fs.symlinkSync(`${dir}/missing-target`, link);
    eq(fs.lchownSync(link, -1, -1), undefined, "lchownSync of a dangling symlink");
    eq(await new Promise((resolve) => fs.lchown(link, -1, -1, resolve)), null, "lchown");
    eq(await fsp.lchown(link, -1, -1), undefined, "fsPromises.lchown");
    throws(() => fs.lchownSync(link, -2, 0), "ERR_OUT_OF_RANGE", "lchownSync with a uid below -1");
    throws(() => fs.lchown(link, 0, 0), "ERR_INVALID_ARG_TYPE", "lchown without a callback");
    if (constants.O_SYMLINK === undefined) {
      deepEq([fs.lchmod, fs.lchmodSync], [undefined, undefined], "lchmod needs O_SYMLINK");
      eq((await fsp.lchmod(link, 0o600).catch((error) => error)).code, "ERR_METHOD_NOT_IMPLEMENTED", "fsPromises.lchmod without O_SYMLINK");
    } else {
      fs.lchmodSync(link, 0o600);
      eq(fs.lstatSync(link).mode & 0o777, 0o600, "lchmodSync changes the symlink's mode");
      await fsp.lchmod(link, 0o640);
      eq(fs.lstatSync(link).mode & 0o777, 0o640, "fsPromises.lchmod");
      throws(() => fs.lchmod(link, "8", () => {}), "ERR_INVALID_ARG_VALUE", "lchmod checks the mode");
    }
  }
  // Signals.
  {
    const file = `${dir}/signals`;
    writeFileSync(file, "signal");
    const aborted = AbortSignal.abort("why");
    let order = [];
    fs.readFile(file, { signal: aborted }, (error) => order.push(`${error.name} ${error.cause}`));
    order.push("after");
    deepEq(order, ["AbortError why", "after"], "readFile calls back at once with an aborted signal");
    const controller = new AbortController();
    const late = new Promise((resolve) => fs.readFile(file, { signal: controller.signal }, resolve));
    controller.abort();
    eq((await late).name, "AbortError", "readFile reports an abort while it reads");
    throws(() => fs.readFile(file, { signal: "x" }, () => {}), "ERR_INVALID_ARG_TYPE", "readFile checks the signal's type");
    throws(() => readdirSync(dir, { signal: 1 }), "ERR_INVALID_ARG_TYPE", "getOptions checks the signal's type");
    eq((await fsp.readFile(file, { signal: aborted }).catch((error) => error)).name, "AbortError", "fsPromises.readFile");
    eq((await fsp.writeFile(file, "x", { signal: aborted }).catch((error) => error)).name, "AbortError", "fsPromises.writeFile");
    eq((await fsp.appendFile(file, "x", { signal: aborted }).catch((error) => error)).name, "AbortError", "fsPromises.appendFile");
    eq(readFileSync(file, "utf8"), "signal", "an aborted write writes nothing");
    const written = new Promise((resolve) => fs.writeFile(file, "y", { signal: aborted }, resolve));
    eq((await written).name, "AbortError", "writeFile");
    const handle = await fsp.open(file, "r+");
    try {
      eq((await handle.readFile({ signal: aborted }).catch((error) => error)).name, "AbortError", "FileHandle.readFile");
      eq((await handle.writeFile("z", { signal: aborted }).catch((error) => error)).name, "AbortError", "FileHandle.writeFile");
      eq(await handle.readFile({ encoding: "utf8", signal: new AbortController().signal }), "signal", "a signal that isn't aborted");
    } finally {
      await handle.close();
    }
  }
  // Vectored reads and writes.
  {
    const file = `${dir}/vectored`;
    const fd = openSync(file, "w+");
    try {
      eq(fs.writevSync(fd, [Buffer.from("ab"), new Uint8Array([99]), Buffer.from("de")], 0), 5, "writevSync");
      eq(fs.writevSync(fd, []), 0, "writevSync without buffers");
      const parts = [Buffer.alloc(2), Buffer.alloc(4)];
      eq(fs.readvSync(fd, parts, 1), 4, "readvSync at a position");
      deepEq(parts.map(String), ["bc", "de\0\0"], "readvSync fills the buffers in order");
      throws(() => fs.readvSync(fd, [Buffer.alloc(1), "x"]), "ERR_INVALID_ARG_TYPE", "readvSync takes only views");
      throws(() => fs.readvSync("x", {}), "ERR_INVALID_ARG_TYPE", "readvSync validates the buffers first");
      eq(throws(() => fs.readvSync(fd, []), "EINVAL", "readvSync without buffers").syscall, "read", "readv errors name read");
      const [written, writtenBuffers] = await new Promise((resolve, reject) =>
        fs.writev(fd, [Buffer.from("XY")], 3, (error, count, buffers) => (error ? reject(error) : resolve([count, buffers]))));
      eq(written, 2, "writev");
      eq(writtenBuffers.length, 1, "writev passes the buffers to the callback");
      const target = [Buffer.alloc(5)];
      const read = await new Promise((resolve) => fs.readv(fd, target, 0, (error, count) => resolve(count)));
      deepEq([read, String(target[0])], [5, "abcXY"], "readv");
      throws(() => fs.readv(fd, [Buffer.alloc(1)], 0), "ERR_INVALID_ARG_TYPE", "readv without a callback");
      eq((await util.promisify(fs.readv)(fd, [Buffer.alloc(1)], 0)).bytesRead, 1, "promisified readv");
    } finally {
      closeSync(fd);
    }
    const handle = await fsp.open(file, "r+");
    try {
      const result = await handle.writev([Buffer.from("1"), Buffer.from("2")], 0);
      deepEq([Object.getPrototypeOf(result), result.bytesWritten, result.buffers.length], [null, 2, 2], "FileHandle.writev");
      const buffers = [Buffer.alloc(3)];
      const readResult = await handle.readv(buffers, 0);
      deepEq([readResult.bytesRead, readResult.buffers === buffers, String(buffers[0])], [3, true, "12c"], "FileHandle.readv");
    } finally {
      await handle.close();
    }
  }
  // Directories created recursively and temporary directories.
  {
    const base = `${dir}/created`;
    mkdirSync(base);
    eq(mkdirSync(`${base}/one/../two`, { recursive: true }), `${base}/one`, "recursive mkdir creates the directory before ..");
    deepEq(sorted(readdirSync(base)), ["one", "two"], "the directories of a path with ..");
    eq(mkdirSync(`${base}/three/.`, { recursive: true }), `${base}/three`, "recursive mkdir of a path that ends with a dot");
    eq(await fsp.mkdir(`${base}/four/five/`, { recursive: true }), `${base}/four`, "recursive mkdir of a path that ends with a slash");
    eq(statSync(`${base}/four/five`).isDirectory(), true, "the innermost directory");
    writeFileSync(`${base}/file`, "");
    eq(failure(() => mkdirSync(`${base}/file`, { recursive: true })).code, "EEXIST", "recursive mkdir of a file");
    if (!wasm) {
      const temporary = [
        fs.mkdtempSync(`${base}/sync-`),
        await fsp.mkdtemp(`${base}/promise-`),
        (await callback((done) => fs.mkdtemp(`${base}/callback-`, done)))[1],
      ];
      deepEq(temporary.map((path) => statSync(path).mode & 0o777), [0o700, 0o700, 0o700], "mkdtemp gives access only to the owner");
    }
  }
  // Paths with symlinks.
  if (!wasm) {
    const base = fs.realpathSync.native(dir) + "/links";
    mkdirSync(`${base}/real/inner`, { recursive: true });
    writeFileSync(`${base}/target`, "");
    fs.symlinkSync("real/inner", `${base}/link`);
    fs.symlinkSync("link", `${base}/second`);
    fs.symlinkSync("loop", `${base}/loop`);
    fs.symlinkSync("nowhere", `${base}/dangling`);
    eq(fs.realpathSync(`${base}/second`), `${base}/real/inner`, "realpath of a symlink to a symlink");
    eq(fs.realpathSync(`${base}/link/../target`), `${base}/target`, "realpath removes .. before it follows symlinks");
    eq(fs.realpathSync(`${base}/missing/../target`), `${base}/target`, "realpath of a missing directory followed by ..");
    deepEq(await callback((done) => fs.realpath(`${base}/link/../target`, done)), [null, `${base}/target`], "realpath with a callback");
    eq(failure(() => fs.realpathSync.native(`${base}/link/../target`)).code, "ENOENT", "realpathSync.native follows symlinks before ..");
    eq((await rejection(fsp.realpath(`${base}/link/../target`))).code, "ENOENT", "fsPromises.realpath follows symlinks before ..");
    const errorOf = ({ code, syscall, path }) => [code, syscall, path];
    deepEq(errorOf(failure(() => fs.realpathSync(`${base}/link/none/x`))), ["ENOENT", "lstat", `${base}/real/inner/none`], "realpath of a missing entry");
    deepEq(errorOf(failure(() => fs.realpathSync(`${base}/loop`))), ["ELOOP", "stat", `${base}/loop`], "realpath of a symlink to itself");
    deepEq(errorOf(failure(() => fs.realpathSync(`${base}/dangling`))), ["ENOENT", "stat", `${base}/dangling`], "realpath of a dangling symlink");

    // Two packages that link to each other.
    const packages = `${dir}/packages`;
    mkdirSync(`${packages}/a/deps`, { recursive: true });
    mkdirSync(`${packages}/b/deps`, { recursive: true });
    fs.symlinkSync("../../b", `${packages}/a/deps/b`);
    fs.symlinkSync("../../a", `${packages}/b/deps/a`);
    const linked = await fsp.readdir(packages, { recursive: true, withFileTypes: true });
    deepEq(
      sorted(linked.map((entry) => `${entry.parentPath}/${entry.name}`.slice(packages.length + 1))),
      ["a", "a/deps", "a/deps/b", "b", "b/deps", "b/deps/a"],
      "fsPromises.readdir with withFileTypes doesn't follow symlinks",
    );
    eq(linked.filter((entry) => entry.isSymbolicLink()).length, 2, "fsPromises.readdir reports symlinks");
  }
  // The `flush` option of `writeFile` and `appendFile`.
  {
    const file = `${dir}/flushed`;
    const chunks = function* () {
      yield "c";
      yield "d";
    };
    writeFileSync(file, "a", { flush: true });
    fs.appendFileSync(file, "b", { flush: true });
    await fsp.appendFile(file, chunks(), { flush: true });
    deepEq(await callback((done) => fs.appendFile(file, "e", { flush: true }, done)), [null], "appendFile with flush");
    await fsp.appendFile(file, "f", { flush: true });
    fs.appendFileSync(file, "g", { flush: null });
    eq(readFileSync(file, "utf8"), "abcdefg", "writes with flush");
    const fd = openSync(file, "w");
    try {
      eq(writeFileSync(fd, "h", { flush: true }), undefined, "writeFileSync of a descriptor with flush");
    } finally {
      closeSync(fd);
    }
    const flush = 1;
    throws(() => writeFileSync(file, "x", { flush }), "ERR_INVALID_ARG_TYPE", "writeFileSync checks flush");
    throws(() => fs.appendFileSync(file, "x", { flush }), "ERR_INVALID_ARG_TYPE", "appendFileSync checks flush");
    throws(() => fs.writeFile(file, "x", { flush }, () => {}), "ERR_INVALID_ARG_TYPE", "writeFile checks flush");
    eq((await rejection(fsp.writeFile(file, "x", { flush }))).code, "ERR_INVALID_ARG_TYPE", "fsPromises.writeFile checks flush");
    eq((await rejection(fsp.writeFile(file, chunks(), { flush }))).code, "ERR_INVALID_ARG_TYPE", "fsPromises.writeFile of an iterable checks flush");
    eq(readFileSync(file, "utf8"), "h", "a write with an invalid flush leaves the file unchanged");
  }
  // Falsy options, and arguments accepted by only some of the variants.
  {
    const file = `${dir}/arguments`;
    writeFileSync(file, "text", { encoding: "", flag: "" });
    fs.appendFileSync(file, "+", { encoding: null, flag: null });
    await fsp.appendFile(file, ["-"], { flag: "" });
    eq(Buffer.isBuffer(readFileSync(file, "")), true, "an empty encoding is the default");
    eq(await fsp.readFile(file, { encoding: "utf8", flag: "" }), "text+-", "falsy flags are the default");
    throws(() => readFileSync(file, { flag: "" }), "ERR_INVALID_ARG_VALUE", "readFileSync refuses an empty flag");

    const none = `${dir}/none`;
    eq(fs.lstatSync(none, { throwIfNoEntry: false }), undefined, "lstatSync with throwIfNoEntry");
    eq((await callback((done) => fs.lstat(none, { throwIfNoEntry: false }, done)))[0].code, "ENOENT", "lstat ignores throwIfNoEntry");
    eq((await rejection(fsp.lstat(none, { throwIfNoEntry: false }))).code, "ENOENT", "fsPromises.lstat ignores throwIfNoEntry");

    const handle = await fsp.open(file, "r+");
    try {
      throws(() => fs.truncateSync(handle.fd, 1), "ERR_INVALID_ARG_TYPE", "truncateSync of a descriptor");
      throws(() => fs.truncate(handle.fd, 1, () => {}), "ERR_INVALID_ARG_TYPE", "truncate of a descriptor");
      throws(() => readFileSync(handle), "ERR_INVALID_ARG_TYPE", "readFileSync of a FileHandle");
      throws(() => writeFileSync(handle, "x"), "ERR_INVALID_ARG_TYPE", "writeFileSync of a FileHandle");
      throws(() => fs.readFile(handle, () => {}), "ERR_INVALID_ARG_TYPE", "readFile of a FileHandle");
      eq((await rejection(fsp.truncate(handle, 1))).code, "ERR_INVALID_ARG_TYPE", "fsPromises.truncate of a FileHandle");
      eq(await fsp.readFile(handle, "utf8"), "text+-", "fsPromises.readFile of a FileHandle");
    } finally {
      await handle.close();
    }

    const clone = failure(() => fs.copyFileSync(file, `${dir}/clone`, constants.COPYFILE_FICLONE_FORCE));
    deepEq([clone.code, clone.syscall, clone.dest], ["ENOSYS", "copyfile", `${dir}/clone`], "COPYFILE_FICLONE_FORCE");
    fs.copyFileSync(file, `${dir}/clone`, constants.COPYFILE_FICLONE);
    eq(readFileSync(`${dir}/clone`, "utf8"), "text+-", "COPYFILE_FICLONE");
  }
  // Open flags about the type of the entry.
  {
    const file = `${dir}/typed`;
    writeFileSync(file, "typed");
    const { O_DIRECTORY, O_NOFOLLOW, O_RDONLY } = constants;
    eq(failure(() => openSync(file, O_RDONLY | O_DIRECTORY)).code, "ENOTDIR", "O_DIRECTORY of a file");
    eq((await rejection(fsp.open(file, O_RDONLY | O_DIRECTORY))).code, "ENOTDIR", "fsPromises.open with O_DIRECTORY of a file");
    const fd = openSync(file, O_RDONLY | O_NOFOLLOW);
    eq(readFileSync(fd, "utf8"), "typed", "O_NOFOLLOW of a file");
    closeSync(fd);
    if (!wasm) {
      fs.symlinkSync("typed", `${dir}/typed-link`);
      eq(failure(() => openSync(`${dir}/typed-link`, O_RDONLY | O_NOFOLLOW)).code, "ELOOP", "O_NOFOLLOW of a symlink");
    }
  }
  // Writes of a `FileHandle` that overlap.
  {
    const file = `${dir}/overlapping`;
    const handle = await fsp.open(file, "w");
    try {
      await Promise.all(["AAAA", "BBBB", "CCCC"].map((text) => handle.write(text)));
    } finally {
      await handle.close();
    }
    deepEq(sorted(readFileSync(file, "latin1")).join(""), "AAAABBBBCCCC", "overlapping writes don't overwrite each other");
  }
  // New files, which have equal creation and modification times on macOS.
  if (process.platform === "darwin") {
    const created = Array.from({ length: 40 }, (_, index) => {
      const file = `${dir}/new-${index}`;
      writeFileSync(file, "");
      return statSync(file);
    });
    deepEq(created.map((stats) => stats.birthtimeMs), created.map((stats) => stats.mtimeMs), "birthtimeMs has the precision of mtimeMs");
  }
  // Copies have the current time unless `preserveTimestamps` is set.
  {
    const old = `${dir}/old/file`;
    mkdirSync(`${dir}/old`);
    writeFileSync(old, "old");
    fs.utimesSync(old, 1000, 2000);
    fs.copyFileSync(old, `${dir}/old-1`);
    fs.copyFileSync(old, `${dir}/old-1`);
    await fsp.copyFile(old, `${dir}/old-2`);
    fs.cpSync(old, `${dir}/old-3`);
    fs.cpSync(`${dir}/old`, `${dir}/old-4`, { recursive: true });
    await fsp.cp(`${dir}/old`, `${dir}/old-5`, { recursive: true, preserveTimestamps: false });
    const copies = ["old-1", "old-2", "old-3", "old-4/file", "old-5/file"];
    deepEq(copies.filter((name) => statSync(`${dir}/${name}`).mtimeMs === 2_000_000), [], "copies don't keep the mtime");
    deepEq(copies.map((name) => readFileSync(`${dir}/${name}`, "utf8")), copies.map(() => "old"), "contents of copies");
    fs.cpSync(old, `${dir}/old-6`, { preserveTimestamps: true });
    eq(statSync(`${dir}/old-6`).mtimeMs, 2_000_000, "preserveTimestamps");
    if (!wasm) {
      fs.chmodSync(old, 0o600);
      fs.copyFileSync(old, `${dir}/old-1`);
      eq(statSync(`${dir}/old-1`).mode & 0o777, 0o600, "copyFileSync copies the permissions to an existing file");
    }
  }
  // Copies of a file onto itself.
  {
    const same = `${dir}/same`;
    const other = `${dir}/./same`;
    writeFileSync(same, "kept");
    const itself = await rejection(fsp.cp(same, other));
    deepEq([itself.code, itself.message.includes("src and dest cannot be the same")], ["ERR_FS_CP_EINVAL", true], "fsPromises.cp of a file onto itself");
    eq(failure(() => fs.cpSync(same, other)).code, "ERR_FS_CP_EINVAL", "cpSync of a file onto itself");
    fs.copyFileSync(same, other);
    eq(failure(() => fs.copyFileSync(same, other, constants.COPYFILE_EXCL)).code, "EEXIST", "COPYFILE_EXCL of a file onto itself");
    if (!wasm) {
      fs.symlinkSync("same", `${dir}/same-link`);
      eq((await rejection(fsp.cp(`${dir}/same-link`, same, { dereference: true }))).code, "ERR_FS_CP_EINVAL", "fsPromises.cp through a symlink onto its target");
    }
    eq(readFileSync(same, "utf8"), "kept", "a file copied onto itself is unchanged");
    fs.copyFileSync(same, `${dir}/exclusive`, constants.COPYFILE_EXCL);
    eq(readFileSync(`${dir}/exclusive`, "utf8"), "kept", "COPYFILE_EXCL");
  }
  // `destroySoon` of a `WriteStream`.
  {
    eq(fs.WriteStream.prototype.destroySoon, fs.WriteStream.prototype.end, "destroySoon is end");
    const soon = createWriteStream(`${dir}/soon`);
    soon.write("a");
    await within(new Promise((resolve) => soon.destroySoon("b", resolve)), "the callback of destroySoon");
    eq(readFileSync(`${dir}/soon`, "utf8"), "ab", "destroySoon writes its chunk");
  }
  // A `fs.watch` listener that throws.
  {
    const directory = `${dir}/throwing`;
    mkdirSync(directory);
    const uncaught = [];
    const onUncaught = (error) => uncaught.push(error.message);
    process.on("uncaughtException", onUncaught);
    const seen = new Set();
    let watcher;
    const all = new Promise((resolve) => {
      watcher = fs.watch(directory, (event, name) => {
        if (seen.has(name) || !["a", "b", "c"].includes(name)) return;
        seen.add(name);
        if (seen.size === 3) resolve();
        if (name === "a") throw new Error("listener");
      });
    });
    for (const name of ["a", "b", "c"]) writeFileSync(`${directory}/${name}`, "");
    await within(all, "changes after the one whose listener throws");
    await new Promise((resolve) => setImmediate(resolve));
    process.off("uncaughtException", onUncaught);
    watcher.close();
    deepEq(uncaught, ["listener"], "exceptions of fs.watch listeners are uncaught");
  }
  // Abort listeners run after `stopImmediatePropagation()`.
  {
    const stopping = () => {
      const controller = new AbortController();
      controller.signal.addEventListener("abort", (event) => event.stopImmediatePropagation());
      return controller;
    };
    for (const recursive of [false, true]) {
      const controller = stopping();
      const watcher = fs.watch(dir, { signal: controller.signal, recursive });
      const closed = new Promise((resolve) => watcher.on("close", resolve));
      controller.abort();
      await within(closed, "closing an aborted watcher");
    }
    const controller = stopping();
    const next = fsp.watch(`${dir}/throwing`, { signal: controller.signal, ignore: () => true }).next();
    controller.abort();
    eq((await within(rejection(next), "aborting fsPromises.watch")).name, "AbortError", "fsPromises.watch");
  }
} finally {
  rmSync(dir, { recursive: true, force: true });
}
eq(existsSync(dir), false, "cleanup");
