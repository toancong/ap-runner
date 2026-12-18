import copy
import unittest
from check_managed import check


def fixture():
    return {
        "runtime": "runsc",
        "user": "65532:65532",
        "active": True,
        "privileged": False,
        "read_only": True,
        "cap_drop": ["ALL"],
        "cap_add": None,
        "security_opt": ["no-new-privileges:true"],
        "pid_mode": "",
        "ipc_mode": "private",
        "network_mode": "isolated_default",
        "port_bindings": {},
        "devices": [],
        "memory": 268435456, "pids_limit": 64,
        "mounts": [{"Type":"volume","Destination":"/var/lib/runner","RW":True}],
    }


class ManagedCheckTest(unittest.TestCase):
    def test_runtime_without_privilege(self):
        self.assertEqual(check(fixture()), [])

    def test_fail_closed_on_default_runtime(self):
        for value in ("runc", "", None):
            with self.subTest(value=value):
                data = {**fixture(), "runtime":value}
                self.assertTrue(check(data))

    def test_refuses_engine_and_host_mounts(self):
        for entry in [
            {"Type":"bind","Destination":"/var/run/docker.sock","RW":False},
            {"Type":"bind","Destination":"/home","RW":False},
            {"Type":"volume","Destination":"/extra","RW":True},
        ]:
            data = copy.deepcopy(fixture())
            data["mounts"].append(entry)
            self.assertTrue(check(data))

    def test_refuses_privilege_host_namespaces_and_listener(self):
        for key, value in [
            ("privileged",True),("user","0"),("cap_add",["SYS_ADMIN"]),("read_only",False),
            ("pid_mode","host"),("ipc_mode","host"),("network_mode","host"),
            ("network_mode","container:other"),("security_opt",["seccomp=unconfined"]),
            ("port_bindings",{"8080/tcp":[{"HostPort":"8080"}]}),("active",False),("memory",0),("pids_limit",-1),
        ]:
            with self.subTest(key=key):
                self.assertTrue(check({**fixture(),key:value}))

    def test_missing_fields_and_untrusted_ids_do_not_pass(self):
        for key in fixture():
            data=fixture()
            del data[key]
            self.assertTrue(check(data),key)
        data={**fixture(),"runtime":"private-value"}
        self.assertNotIn("private-value", " ".join(check(data)))
