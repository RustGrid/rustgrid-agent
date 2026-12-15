"""Submit an unchanged App Platform spec once, only against the approved deployment."""
import http.client
import json
import os
import re
import time
import uuid


class CheckError(Exception):
    pass


def failure_detail(response):
    """Emit only fixed categories, documented scope names and a canonical trace UUID."""
    raw = response.read(16384)
    try:
        data = json.loads(raw)
    except (ValueError, UnicodeError, RecursionError):
        data = {}
    if not isinstance(data, dict):
        data = {}
    details = []
    for value in (data.get("request_id"), response.getheader("X-Request-Id")):
        if isinstance(value, str) and re.fullmatch(r"[a-fA-F0-9-]{36}", value):
            try:
                trace = uuid.UUID(value)
            except ValueError:
                continue
            details.append(f"request_id={trace}")
            break
    message = str(data.get("message", "")).lower()
    if "insufficient_scope" in str(response.getheader("WWW-Authenticate")):
        details.append("insufficient_scope")
    elif "scope" in message:
        details.append("scope mentioned")
    elif "not authorized" in message or "permission" in message or "forbidden" in message:
        details.append("authorization denied")
    elif raw.lstrip().lower().startswith((b"<!doctype html", b"<html")):
        details.append("HTML response")
    elif data:
        details.append("API response")
    for scope in ("app:read", "app:update", "database:read", "database:update",
                  "database:create", "project:read"):
        if scope in message:
            details.append(f"mentions {scope}")
    return " (" + ", ".join(details) + ")" if details else ""


def request(method, operation, body=None, *, suffix=""):
    app_id = uuid.UUID(os.environ["DO_APP_ID"])
    token = os.environ["DIGITALOCEAN_ACCESS_TOKEN"]
    if not token:
        raise CheckError("Missing deployment credential")
    connection = http.client.HTTPSConnection("api.digitalocean.com", timeout=45)
    try:
        path = f"/v2/apps/{app_id}{suffix}"
        if method == "POST":
            path = "/v2/apps/propose"
            body = {"app_id": str(app_id), "spec": body}
        connection.request(method, path,
                           None if body is None else json.dumps(body).encode(),
                           {"Authorization": f"Bearer {token}", "Content-Type": "application/json"})
        response = connection.getresponse()
        if response.status != 200:
            # Never include response bodies, headers or configuration in logs.
            detail = failure_detail(response)
            raise CheckError(f"{operation} ({method}) returned HTTP {response.status}{detail}")
        print(f"{operation} ({method}) returned HTTP 200", flush=True)
        if method == "POST":
            return
        return json.load(response)["deployment" if suffix else "app"]
    finally:
        connection.close()


def idle(app):
    return not (app.get("pending_deployment") or app.get("in_progress_deployment"))


def check_encrypted_settings(value):
    if isinstance(value, dict):
        if value.get("type") == "SECRET" and not str(value.get("value", "")).startswith("EV["):
            raise CheckError("Cannot safely preserve a masked setting")
        for item in value.values():
            check_encrypted_settings(item)
    elif isinstance(value, list):
        for item in value:
            check_encrypted_settings(item)


def baseline(app, expected):
    active = app.get("active_deployment") or {}
    if not idle(app) or active.get("phase") != "ACTIVE" or active.get("id") != expected:
        raise CheckError("Expected an idle app with the approved active deployment")
    spec = app.get("spec")
    if not spec or spec != active.get("spec"):
        raise CheckError("Active and configured specs differ")
    check_encrypted_settings(spec)
    services = [s for s in spec.get("services", []) if s.get("name") == "rustgrid"]
    if len(services) != 1 or services[0].get("github", {}).get("repo") != "RustGrid/rustgrid":
        raise CheckError("Unexpected backend service")
    keys = {e["key"] for e in services[0].get("envs", [])}
    if not {"HOSTED_AGENTS_AGENT_DOWNLOAD_URL", "HOSTED_AGENTS_AGENT_SHA256",
            "AGENT_LATEST_VERSION"} <= keys:
        raise CheckError("Incomplete hosted agent settings")
    return spec


def check(expected, api=request, pause=time.sleep):
    first = api("GET", "Read app")
    spec = baseline(first, expected)
    deployment = api("GET", "Read active deployment", suffix=f"/deployments/{expected}")
    if deployment.get("id") != expected or deployment.get("phase") != "ACTIVE":
        raise CheckError("Deployment lookup does not match approved app")
    api("POST", "Validate unchanged spec", spec)
    current = api("GET", "Recheck app")
    if baseline(current, expected) != spec or current.get("updated_at") != first.get("updated_at"):
        raise CheckError("App changed during preflight")
    result = api("PUT", "Submit unchanged app", {"spec": spec, "update_all_source_versions": False})
    if result.get("spec") != spec:
        raise CheckError("Unexpected returned spec. Inspect the app before any further action")
    pending = result.get("pending_deployment") or result.get("in_progress_deployment")
    target = pending["id"] if pending else result["active_deployment"]["id"]
    for _ in range(90):
        pause(20)
        live = api("GET", "Verify deployment")
        if live.get("spec") != spec:
            raise CheckError("App changed during verification")
        if idle(live):
            baseline(live, target)
            print("Confirmed the active deployment with unchanged settings")
            return
    raise CheckError("Timed out waiting for the active deployment")


if __name__ == "__main__":
    try:
        check(str(uuid.UUID(os.environ["EXPECTED_DEPLOYMENT"])))
    except CheckError as error:
        raise SystemExit(str(error)) from None
    except Exception as error:
        raise SystemExit(f"Hosted check failed ({type(error).__name__})") from None
