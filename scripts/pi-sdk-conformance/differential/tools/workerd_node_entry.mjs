import { registerLazyBedrockProvider } from "@earendil-works/pi-ai/lazy-bedrock-provider";
import { registerLazyOAuthFlows } from "@earendil-works/pi-ai/lazy-oauth";
import { radiusProvider } from "@earendil-works/pi-ai/providers/radius";

// This entry is bundled with bedrock_host_cases and radius_lazy_cases.
export default { async fetch(_request, { PEER, BUILD_PROFILE }) {
	const radius = "lazy-radius";
	const store = new InMemoryCredentialStore();
	const models = createModels({
		credentials: store, authContext: { async env() {}, async fileExists() { return false; } },
	});
	const loads = () => [...(globalThis.opiFixtureLoads ?? [])];
	const run = await exerciseHost(PEER, {
		async register() {
			registerLazyBedrockProvider();
			registerLazyOAuthFlows();
			models.setProvider(radiusProvider({ id: radius, name: "Fixture Radius", gateway: `${PEER}/tenant/` }));
			check(await models.checkAuth(radius) === undefined, "empty Radius check");
			check(await models.getAuth(radius) === undefined, "empty Radius lookup");
		},
		loads,
		firstCallOnly: BUILD_PROFILE === "browser",
	});
	const radiusLoads = [];
	const radiusOAuth = BUILD_PROFILE === "node"
		? await exerciseRadiusOAuth(models, store, radius, (label) => awaitReached(PEER, label), () => radiusLoads.push(loads()))
		: [];
	return Response.json({ ...run, radius: radiusOAuth, radius_loads: radiusLoads });
} };
