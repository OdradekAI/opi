// Test preload for the pinned Pi Radius source suite. Limit the override to
// the browser's fixed callback so gateway requests still use the native client.
const fetch = globalThis.fetch;
globalThis.fetch = (input, init) => {
	const url = new URL(input instanceof Request ? input.url : input);
	if (url.origin !== "http://127.0.0.1:1456" || url.pathname !== "/oauth/callback") {
		return fetch(input, init);
	}
	const headers = new Headers(init?.headers ?? (input instanceof Request ? input.headers : undefined));
	headers.set("connection", "close");
	return fetch(input, { ...init, headers });
};
