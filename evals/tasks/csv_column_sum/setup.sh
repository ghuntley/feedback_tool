set -euo pipefail
cat > sales.csv << 'S'
id,customer,amount,region
1,"Smith, John",120,north
2,Acme,80,south
3,"Doe, Jane",200,"east, coastal"
4,Initech,100,west
S
