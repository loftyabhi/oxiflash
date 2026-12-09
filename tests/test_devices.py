import unittest

from oxiflash.devices import GIB, MIB, MIN_SIZE, cluster_sizes, format_capacity, format_cluster_label, usb_devices


def disk(name, number, **fields):
    record = {
        "path": f"/dev/{name}",
        "type": "disk",
        "tran": "usb",
        "subsystems": "",
        "rm": True,
        "ro": False,
        "size": MIN_SIZE,
        "model": "USB",
        "mountpoints": [None],
        "maj:min": f"8:{number}",
        "disk-seq": number + 1,
    }
    return dict(record, **fields)


class DeviceSelectionTests(unittest.TestCase):
    def test_usb_candidates_and_order(self):
        flash = disk("sdb", 16, size=2 * MIN_SIZE, mountpoints=["/media/user/FILES"])
        adapter = disk("sdc", 32, tran="scsi", subsystems="block:scsi:usb:pci")
        fixed = disk("sdd", 48, rm=False)
        devices = [flash, fixed, adapter]
        normal = usb_devices(devices, False, set())
        self.assertEqual([d.path for d in normal], ["/dev/sdc", "/dev/sdb"])
        self.assertEqual(normal[1].mounts, ("/media/user/FILES",))
        self.assertEqual(len(usb_devices(devices, True, set())), 3)

    def test_exclusions_also_apply_with_fixed_enabled(self):
        for fields in [
            {"tran": "sata"},
            {"ro": True},
            {"size": MIN_SIZE - 1},
            {"type": "part"},
            {"disk-seq": None},
            {"children": [disk("sdb1", 17, type="part", mountpoints=["/boot/efi"])]},
            {"children": [disk("sdb1", 17, type="part", mountpoints=["[SWAP]"])]},
            {"children": [disk("dm-0", 17, type="crypt")]},
        ]:
            with self.subTest(fields=fields):
                self.assertFalse(usb_devices([disk("sdb", 16, **fields)], True, set()))
        parent = disk("sdb", 16, children=[disk("sdb1", 17, type="part")])
        self.assertFalse(usb_devices([parent], True, {"8:17"}))

    def test_replug_with_reused_device_number(self):
        before = disk("sdb", 16)
        after = dict(before, **{"disk-seq": before["disk-seq"] + 1})
        self.assertNotEqual(
            usb_devices([before], False, set())[0].identity,
            usb_devices([after], False, set())[0].identity,
        )

    def test_cluster_sizing_and_formatting(self):
        default_fat, allowed_fat = cluster_sizes("FAT32", 62 * GIB)
        self.assertEqual(default_fat, 32768)
        self.assertEqual(allowed_fat, [16384, 32768, 65536])
        default_ntfs, allowed_ntfs = cluster_sizes("NTFS", 62 * GIB)
        self.assertEqual(default_ntfs, 4096)
        self.assertIn(65536, allowed_ntfs)
        self.assertEqual(format_cluster_label(32768, is_default=True), "32 kilobytes (Default)")
        self.assertEqual(format_capacity(62_030_000_000), "62.03 GB")


if __name__ == "__main__":
    unittest.main()
