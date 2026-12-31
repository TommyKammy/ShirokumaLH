.PHONY: demo-bi demo-bi-tlc demo-bi-10m-tlc demo demo-test demo-tlc demo-python demo-python-tlc demo-dbt demo-dbt-tlc demo-dbt-1m-tlc demo-dbt-10m-tlc demo-clean demo-build

demo-build:
	bash scripts/quickstart.sh build

demo-bi demo-bi-tlc demo-bi-10m-tlc demo demo-test demo-tlc demo-python demo-python-tlc demo-dbt demo-dbt-tlc demo-dbt-1m-tlc demo-dbt-10m-tlc: demo-build
	bash scripts/quickstart.sh $@

demo-clean:
	bash scripts/quickstart.sh clean
