# Get current datetime string in yyMMdd_HHmm format
$timestamp = Get-Date -Format "yyMMdd_HHmm"

$MSSQL_DATABASE = "FMS_UAT"

# Execute your backup command
Write-Host "Running backup for snapshot-$MSSQL_DATABASE-$timestamp..."

Set-Variable RUST_LOG=debug

cargo run -- backup -o "snapshots/${MSSQL_DATABASE}__${timestamp}" --db-name="${MSSQL_DATABASE}"  -j 12 --exclude-table "dbo.Log*,dbo.*_Old,dbo.*_(\d+)" --exclude-table "dbo.*_0507,dbo.*_261120" --exclude-table "dbo.tempAmountTable*" --chunk-rows
# --exclude-table "dbo.FMS_Voucher*,dbo.FMS_GeneralLedger,dbo.FMS_*Ledger*"

# tar -cf "snapshots_archive/FMS_UAT__${timestamp}.zip" "snapshots/FMS_UAT__${timestamp}"

# Equivalent to batch 'pause'
Read-Host -Prompt "Press Enter to exit"



# =FMSBudgetBalance("700000..999999,163210","0450*,0650*","skhl","01/04/2020","30/04/2020","Model Name|Fiscal Year Code|Description|Currency|Allocation Key|Status","2021","2020-04","Water","HKD","100%Allocation(Mth-01)","Active")
