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
        self.api = Mock(side_effect=responses)
        probe.check("approved", api=self.api, pause=lambda seconds: None)

    def test_exact_spec_without_source_update(self):
        self.run_check(app(), app(), app(), app())
        self.assertEqual([call.args[0] for call in self.api.call_args_list], ["GET","GET","PUT","GET"])
        self.assertEqual(self.api.call_args_list[2].args[2],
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
            self.assertTrue(all(call.args[0] == "GET" for call in self.api.call_args_list))

    def test_reject_unexpected_result(self):
        with self.assertRaises(probe.CheckError):
            self.run_check(app(), app(), app(), app("other"))

    def test_no_retry_on_denial(self):
        with self.assertRaises(probe.CheckError):
            self.run_check(app(), app(), probe.CheckError("denied"))
        self.assertEqual(self.api.call_count, 3)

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
        response.read.assert_not_called()


if __name__ == "__main__":
    unittest.main()
