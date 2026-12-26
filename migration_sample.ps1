$timestamp = Get-Date -Format "yyMMdd_HHmm"

$MSSQL_DATABASE__SOURCE = "FMS_SIT"
$MSSQL_DATABASE__TARGET = "FMS_UAT"
# $__OTHER_SNAPSHOT_PARAM =  "-j 12 --exclude-table "dbo.Log*,dbo.*_Old,dbo.*_(\d+),dbo.temp*" --exclude-table "dbo.*_0507,dbo.*_261120"
Write-Host "Running backup for snapshot-$MSSQL_DATABASE__SOURCE-$timestamp..."

$SOURCE_SNAPSHOT_PATH = "snapshots/fms_migrate/_snap/${MSSQL_DATABASE__SOURCE}__${timestamp}"
$TARGET_SNAPSHOT_PATH = "snapshots/fms_migrate/_snap/${MSSQL_DATABASE__TARGET}__${timestamp}"

cargo run -- backup  -o $SOURCE_SNAPSHOT_PATH --db-name="${MSSQL_DATABASE__SOURCE}" --skip-data -j 12 --exclude-table "dbo.Log*,dbo.*_Old,dbo.*_(\d+),dbo.temp*"

cargo run -- backup  -o $TARGET_SNAPSHOT_PATH  --db-name="${MSSQL_DATABASE__TARGET}" --skip-data -j 12 --exclude-table "dbo.Log*,dbo.*_Old,dbo.*_(\d+),dbo.temp*"

# :: add the new migration change
cargo run -- migrate new  -C snapshots/fms_migrate --from-source=$SOURCE_SNAPSHOT_PATH --from-target=$TARGET_SNAPSHOT_PATH  example_for_demo
;
