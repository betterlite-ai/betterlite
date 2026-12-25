const required = (name: string): string => {
  const value = process.env[name];
  if (value === undefined || value === "") {
    throw new Error(`${name} is not set: run the browser steps through tools/dashboard/browser-check.sh`);
  }
  return value;
};

const optional = (name: string): string | null => {
  const value = process.env[name];
  return value === undefined || value === "" ? null : value;
};

// tools/dashboard-browser/tests/support starts the gateway and passes these values to every browser run.
export const dashboard = {
  origin: required("DASHBOARD_ORIGIN"),
  rootPath: optional("DASHBOARD_ROOT_PATH") ?? "",
  username: required("DASHBOARD_UI_USERNAME"),
  password: required("DASHBOARD_UI_PASSWORD"),
  authHeader: optional("DASHBOARD_AUTH_HEADER") ?? "Authorization",
  logoUrl: optional("DASHBOARD_LOGO_URL"),
  faviconUrl: optional("DASHBOARD_FAVICON_URL"),
  artifacts: required("DASHBOARD_ARTIFACTS"),
  providerPort: optional("DASHBOARD_PROVIDER_PORT"),
};

export const proxyPath = (route: string): string => `${dashboard.rootPath}${route}`;

export const uiPath = (segment: string): string => proxyPath(`/ui/${segment}`);

// SERVER_ROOT_PATH rewrites the discovery path in the exported scripts, so under a root it names the root.
export const DISCOVERY =
  dashboard.rootPath === "" ? "/litellm/.well-known/litellm-ui-config" : proxyPath("/.well-known/litellm-ui-config");
