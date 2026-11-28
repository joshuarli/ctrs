from pathlib import Path
import sys

from diagnostics import storage_space_pilot

root = Path.cwd()
storage_space_pilot.runner.REPO = root
storage_space_pilot.runner.WORK = root / '.work/tmp/mac-storage-space'
storage_space_pilot.main()
