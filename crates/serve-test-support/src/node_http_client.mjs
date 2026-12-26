// The server of the scenarios in `node_http_client.rs`. `/<scenario>?<port>` runs a scenario against
// the upstream on that port and responds with its result.
import http from 'node:http';
import https from 'node:https';

/** Start a request, and record the events it and its response emit. */
function start(port, path, options, onResponse) {
    const events = [];
    const request = http.request({ host: '127.0.0.1', port, path, ...options });
    for (const name of ['socket', 'finish', 'continue', 'abort', 'timeout', 'close']) {
        request.on(name, () => events.push(name));
    }
    const describe = ({ code, message, syscall, address, port, hostname }) =>
        [code, message, syscall, address, port && 'port', hostname].filter(Boolean).join('|');
    request.on('error', (error) => events.push(`error ${describe(error)}`));
    const closed = new Promise((resolve) => request.on('close', resolve));
    const body = new Promise((resolve) => {
        request.on('response', (response) => {
            events.push(`response ${response.statusCode}`);
            let text = '';
            response.setEncoding('latin1');
            response.on('data', (chunk) => (text += chunk));
            for (const name of ['end', 'aborted']) response.on(name, () => events.push(name));
            response.on('error', (error) => events.push(`response error ${describe(error)}`));
            response.on('close', () => {
                events.push(`response close ${response.complete}`);
                resolve(text);
            });
            onResponse?.(response, request);
        });
    });
    return { request, events, closed, body };
}

/** Resolves once the work that is due ran. */
const settled = () => new Promise((resolve) => setTimeout(resolve, 20));

async function eventsOf({ closed, events }) {
    await closed;
    await settled();
    return events.join(', ');
}

/**
 * After how many milliseconds the request of the `unsent` scenario timed out, or `pending` before
 * that. It is `undefined` in an instance that didn't run the scenario.
 */
let unsentTimeout;

const scenarios = {
    async whole(port) {
        const { request, body } = start(port, '/describe', {
            method: 'POST',
            headers: { 'X-A': ['1', '2'], 'Proxy-Authorization': 'x' },
        });
        request.end('hello');
        return body;
    },
    async bodiless(port) {
        const { request, body } = start(port, '/describe', { method: 'DELETE' });
        request.end();
        return body;
    },
    async streamed(port) {
        const { request, body } = start(port, '/describe', { method: 'POST' });
        request.write('he');
        await settled();
        request.write('llo');
        request.end();
        return body;
    },
    async backpressure(port) {
        const { request, body } = start(port, '/describe', { method: 'POST' });
        const chunk = Buffer.alloc(256 * 1024, 'x');
        let drains = 0;
        let written = 0;
        for (let i = 0; i < 40; i++) {
            const flushed = request.write(chunk, () => written++);
            if (!flushed) {
                await new Promise((resolve) => request.once('drain', resolve));
                drains++;
            }
        }
        request.end();
        return `${await body} drained ${drains > 1} written ${written}`;
    },
    // The upstream sends each chunk back before the next one is written.
    async duplex(port) {
        const { request, body } = start(port, '/duplex', { method: 'POST' }, async (response) => {
            for (const chunk of ['b', 'c']) {
                await new Promise((resolve) => response.once('data', resolve));
                request.write(chunk);
            }
            await new Promise((resolve) => response.once('data', resolve));
            request.end();
        });
        request.write('a');
        return body;
    },
    async early(port) {
        const { request, events, body } = start(port, '/early', { method: 'POST' });
        request.write('a');
        const text = await body;
        request.end('b');
        await settled();
        return `${text} ${events.filter((event) => event.startsWith('response')).join(', ')}`;
    },
    close: (port) => {
        const started = start(port, '/close');
        started.request.end();
        return eventsOf(started);
    },
    cut: (port) => {
        const started = start(port, '/cut');
        started.request.end();
        return eventsOf(started);
    },
    refused: (port) => {
        const started = start(port, '/');
        started.request.end();
        return eventsOf(started);
    },
    lookup: () => {
        const started = start(80, '/', { host: 'missing.invalid' });
        started.request.end();
        return eventsOf(started);
    },
    blocked: (port) => {
        const lookup = (name, options, callback) => callback(new Error(`no ${name}`));
        const started = start(port, '/describe', { host: 'blocked.example', lookup });
        started.request.end();
        return eventsOf(started);
    },
    async trailers(port) {
        let trailers;
        const { request, body } = start(port, '/trailers', {}, (response) => {
            response.on('end', () => (trailers = response.trailers));
        });
        request.end();
        return `${await body} ${JSON.stringify(trailers)}`;
    },
    async timeout(port) {
        const started = start(port, '/silent', { timeout: 50 });
        started.request.on('timeout', () => started.request.destroy());
        started.request.end();
        return eventsOf(started);
    },
    async unsent(port) {
        const begin = performance.now();
        unsentTimeout = 'pending';
        const { request } = start(port, '/silent', { timeout: 50 });
        request.on('timeout', () => {
            unsentTimeout = performance.now() - begin;
            request.destroy();
        });
        return 'open';
    },
    async 'unsent-timeout'() {
        if (typeof unsentTimeout !== 'number') return unsentTimeout ?? 'another instance';
        return unsentTimeout < 250 ? 'in time' : `after ${unsentTimeout} ms`;
    },
    async signal(port) {
        const controller = new AbortController();
        const started = start(port, '/silent', { signal: controller.signal });
        started.request.end();
        await settled();
        controller.abort();
        return eventsOf(started);
    },
    async continue(port) {
        const { request, events, body } = start(port, '/describe', {
            method: 'POST',
            headers: { Expect: '100-continue', 'Content-Length': 2 },
        });
        request.on('continue', () => request.end('ok'));
        return `${await body} ${events.includes('continue')}`;
    },
    // The third request gets the socket that one of the other two frees.
    async agent(port) {
        const agent = new http.Agent({ keepAlive: true, maxSockets: 2 });
        const started = [1, 2, 3].map(() => start(port, '/describe', { agent }));
        const count = (pool) => Object.values(pool).reduce((sum, { length }) => sum + length, 0);
        for (const { request } of started) request.end();
        const before = [count(agent.sockets), count(agent.requests)];
        await Promise.all(started.map(({ closed }) => closed));
        await settled();
        const after = [count(agent.sockets), count(agent.requests), count(agent.freeSockets)];
        const reused = start(port, '/describe', { agent });
        reused.request.end();
        await reused.closed;
        agent.destroy();
        return JSON.stringify([before, after, reused.request.reusedSocket]);
    },
    // Code that observes the bytes of a socket sees them, from when it starts to, and doesn't change
    // the response or the byte counts.
    async observed(port) {
        const observers = {
            nothing: () => {},
            listener: (socket, see) => socket.on('data', see),
            emit: (socket, see) => {
                const { emit } = socket;
                socket.emit = function (event, ...args) {
                    if (event === 'data') see(args[0]);
                    return emit.call(this, event, ...args);
                };
            },
            push: (socket, see) => {
                const { push } = socket;
                socket.push = function (chunk, ...args) {
                    if (chunk) see(chunk);
                    return push.call(this, chunk, ...args);
                };
            },
            write: (socket, see) => {
                const { write } = socket;
                socket.write = function (chunk, ...args) {
                    see(chunk);
                    return write.call(this, chunk, ...args);
                };
            },
            pause: async (socket, see, response) => {
                response?.pause();
                await settled();
                response?.resume();
            },
        };
        const failures = [];
        const counts = {};
        const get = async (path, agent, onSocket, onResponse) => {
            const started = start(port, path, { agent, method: 'POST' }, onResponse);
            started.request.on('socket', onSocket);
            started.request.end('request body');
            const body = await started.body;
            await settled();
            return { body, socket: started.request.socket, request: started.request };
        };
        for (const path of ['/parts/length', '/parts/chunked']) {
            for (const when of ['socket', 'response']) {
                for (const [name, observe] of Object.entries(observers)) {
                    const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
                    const seen = [];
                    const see = (chunk) => seen.push(Buffer.from(chunk));
                    // The socket is connected, and the shortcuts are possible, from the second
                    // request on.
                    const { socket } = await get(path, agent, () => {});
                    const start = [socket.bytesRead, socket.bytesWritten];
                    const result = await get(
                        path,
                        agent,
                        (socket) => when === 'socket' && observe(socket, see),
                        (response) => when === 'response' && observe(response.socket, see, response),
                    );
                    const read = socket.bytesRead - start[0];
                    const written = socket.bytesWritten - start[1];
                    const check = (what, passed) =>
                        passed || failures.push(`${path} ${when} ${name}: ${what}`);
                    check('body', result.body === 'ab'.repeat(150_000));
                    check('reused', result.request.reusedSocket && result.socket === socket);
                    counts[path] ??= [read, written];
                    check(`written ${written}`, written === counts[path][1]);
                    if (path === '/parts/length') check(`read ${read}`, read === counts[path][0]);
                    const bytes = Buffer.concat(seen).toString('latin1');
                    if (name === 'write') {
                        const sent = bytes.startsWith('POST /parts') && bytes.endsWith('request body');
                        check('sent bytes', when === 'response' || sent);
                    } else if (name !== 'nothing' && name !== 'pause') {
                        const head = bytes.startsWith('HTTP/1.1 200 OK\r\n');
                        check('head', head === (when === 'socket'));
                        check('received bytes', bytes.includes('ab'.repeat(1000)));
                        if (when === 'socket') check('all bytes', bytes.length === read);
                    }
                    const { body } = await get(path, agent, () => {});
                    check('next body', body.length === 300_000);
                    agent.destroy();
                }
            }
        }
        return failures.join('; ') || 'passed';
    },
    // The requests of concurrent served requests share the sockets of one agent.
    async shared(port) {
        const { request, body } = start(port, '/describe', { agent: shared });
        request.end();
        return body;
    },
    async secure(port) {
        const events = [];
        const request = https.request({ host: '127.0.0.1', port, path: '/describe' });
        request.on('socket', (socket) => events.push(`encrypted ${socket.encrypted}`));
        request.on('error', () => events.push('error'));
        const closed = new Promise((resolve) => request.on('close', resolve));
        request.end();
        await closed;
        return events.join(', ');
    },
};

const shared = new http.Agent({ keepAlive: true, maxSockets: 1 });

http.createServer(async (request, response) => {
    const [path, port] = request.url.slice(1).split('?');
    try {
        response.end(String(await scenarios[path](Number(port))));
    } catch (error) {
        response.end(`threw ${error.stack}`);
    }
}).listen(0);
