"""Offline tests for the manually approved App Platform check."""
import copy
import os
import unittest
from unittest.mock import Mock, patch

import hosted_access as probe


def app(deployment="approved"):
    spec = {"services": [{"name": "rustgrid", "github": {"repo": "RustGrid/rustgrid"},
                          "envs": [{"key": k, "value": "fixture"} for k in (
                              "HOSTED_AGENTS_AGENT_DOWNLOAD_URL", "HOSTED_AGENTS_AGENT_SHA256",
                              "AGENT_LATEST_VERSION", "UNRELATED")]}]}
    return {"spec": spec, "active_deployment": {
        "id": deployment, "phase": "ACTIVE", "spec": copy.deepcopy(spec)}}


class HostedAccessTest(unittest.TestCase):
    def run_check(self, *responses):
        self.api = Mock(side_effect=[responses[0], responses[0]["active_deployment"],
                                     None, *responses[1:]])
        probe.check("approved", api=self.api, pause=lambda seconds: None)

    def test_exact_spec_without_source_update(self):
        self.run_check(app(), app(), app(), app())
        self.assertEqual([call.args[0] for call in self.api.call_args_list],
                         ["GET", "GET", "POST", "GET", "PUT", "GET"])
        self.assertEqual(self.api.call_args_list[4].args[2],
                         {"spec": app()["spec"], "update_all_source_versions": False})

    def test_wait_for_new_deployment(self):
        pending = dict(app(), pending_deployment={"id": "next"})
        self.run_check(app(), app(), pending, pending, app("next"))

    def test_refuse_drift_or_ambiguous_target(self):
        mismatch = app()
        mismatch["spec"]["services"][0]["name"] = "elsewhere"
        duplicate = app()
        for spec in (duplicate["spec"], duplicate["active_deployment"]["spec"]):
            spec["services"] *= 2
        masked = app()
        for spec in (masked["spec"], masked["active_deployment"]["spec"]):
            spec["services"][0]["envs"].append({"type": "SECRET", "value": "*****"})
        for other in (masked, app("unapproved"), dict(app(), pending_deployment={"id": "pending"}),
                      dict(app(), updated_at="changed"), mismatch, duplicate):
            with self.assertRaises(probe.CheckError):
                self.run_check(app(), other)
            self.assertTrue(all(call.args[0] != "PUT" for call in self.api.call_args_list))

    def test_reject_unexpected_result(self):
        with self.assertRaises(probe.CheckError):
            self.run_check(app(), app(), app(), app("other"))

    def test_no_retry_on_denial(self):
        with self.assertRaises(probe.CheckError):
            self.run_check(app(), app(), probe.CheckError("denied"))
        self.assertEqual(self.api.call_count, 5)

    @patch.dict(os.environ, DO_APP_ID="00000000-0000-4000-8000-000000000001",
                DIGITALOCEAN_ACCESS_TOKEN="private-fixture")
    @patch("hosted_access.http.client.HTTPSConnection")
    def test_proposal_and_deployment_endpoints(self, client):
        conn = client.return_value
        response = conn.getresponse.return_value
        response.status = 200
        app_id = os.environ["DO_APP_ID"]
        probe.request("POST", "Validate", {"name": "fixture"})
        method, path, body, _ = conn.request.call_args.args
        self.assertEqual((method, path), ("POST", "/v2/apps/propose"))
        self.assertEqual(probe.json.loads(body), {"app_id": app_id, "spec": {"name": "fixture"}})
        response.read.return_value = b'{"deployment":{"phase":"ACTIVE"}}'
        result = probe.request("GET", "Read", suffix="/deployments/approved")
        self.assertEqual(conn.request.call_args.args[:3],
                         ("GET", f"/v2/apps/{app_id}/deployments/approved", None))
        self.assertEqual(result["phase"], "ACTIVE")

    @patch.dict(os.environ, DO_APP_ID="00000000-0000-4000-8000-000000000001",
                DIGITALOCEAN_ACCESS_TOKEN="private-fixture")
    @patch("hosted_access.http.client.HTTPSConnection")
    def test_403_does_not_expose_response(self, client):
        response = client.return_value.getresponse.return_value
        response.status = 403
        response.read.return_value = b"private-fixture"
        with self.assertRaises(probe.CheckError) as error:
            probe.request("PUT", "Submit unchanged app", {})
        self.assertEqual(str(error.exception), "Submit unchanged app (PUT) returned HTTP 403")
        response.read.assert_called_once_with(16384)

    def test_diagnostics_only_emit_allowed_fields(self):
        response = Mock()
        response.getheader.return_value = "private-fixture"
        response.read.return_value = (
            b'{"message":"missing scope database:update private-fixture",'
            b'"request_id":"01234567-89ab-cdef-0123-456789abcdef","id":"private-fixture"}')
        self.assertEqual(probe.failure_detail(response),
                         " (request_id=01234567-89ab-cdef-0123-456789abcdef, "
                         "scope mentioned, mentions database:update)")
        response.read.return_value = b'{"request_id":"private-fixture","message":"private-fixture"}'
        self.assertEqual(probe.failure_detail(response), " (API response)")
        response.read.return_value = b"<html>private-fixture"
        self.assertEqual(probe.failure_detail(response), " (HTML response)")

    def test_no_write_when_deployment_or_proposal_fails(self):
        for results in ([app(), {"id": "other", "phase": "ACTIVE"}],
                        [app(), app()["active_deployment"], probe.CheckError("denied")]):
            api = Mock(side_effect=results)
            with self.assertRaises(probe.CheckError):
                probe.check("approved", api=api)
            self.assertFalse(any(c.args[0] == "PUT" for c in api.call_args_list))


if __name__ == "__main__":
    unittest.main()
