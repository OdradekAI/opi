import assert from "node:assert/strict";

const login = ["fixture-login", "fixture-refresh"];
const rotated = ["fixture-rotated", "fixture-new-refresh"];

export async function exerciseRadiusOAuth(models, credentials, radius, reached, onLogin) {
	async function stored() {
		const current = await credentials.read(radius);
		if (!current) return "empty";
		assert.equal(current.type, "oauth");
		if (current.access === login[0] && current.refresh === login[1]) return "login";
		if (current.access === rotated[0] && current.refresh === rotated[1]) return "rotated";
		return "unexpected";
	}
	const oauth = [];
	for (const [scenario, method] of [
		["pre-cancel", "device-code"], ["first-discovery-failure", "browser"],
		["cancel-discovery", "browser"], ["device-login", "device-code"],
	]) {
		const cancel = new AbortController();
		if (scenario === "pre-cancel") cancel.abort();
		let prompts = 0;
		let devices = 0;
		let bodyDetail = false;
		const operation = models.login(radius, "oauth", {
			signal: cancel.signal,
			async prompt(prompt) {
				prompts++;
				assert.equal(prompt.type, "select");
				assert.deepEqual(prompt.options.map((entry) => entry.id), ["browser", "device-code"]);
				return method;
			},
			notify(notice) {
				assert.equal(notice.type, "device_code");
				assert.equal(notice.userCode, "OPEN-123");
				devices++;
			},
		}).then(
			(credential) => {
				assert.equal(credential.access === login[0], true);
				return "ok";
			},
			(error) => {
				bodyDetail = error.message.includes("fixture-sensitive-error-detail");
				return error.name === "AbortError" ? "aborted" : "error";
			},
		);
		if (scenario === "cancel-discovery") {
			await reached("discovery");
			cancel.abort();
		}
		oauth.push({ case: scenario, outcome: await operation, stored: await stored(), prompts, devices, body_detail: bodyDetail });
		onLogin(scenario);
	}
	assert.equal((await models.checkAuth(radius)).type, "oauth");
	for (const scenario of ["refresh", "reuse"]) {
		const auth = await models.getAuth(radius);
		assert.equal(auth?.auth.apiKey === rotated[0], true);
		oauth.push({ case: scenario, outcome: "ok", stored: await stored(), prompts: 0, devices: 0, body_detail: false });
		onLogin(scenario);
	}
	return oauth;
}
