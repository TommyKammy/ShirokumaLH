.PHONY: demo demo-test demo-tlc demo-python demo-python-tlc demo-dbt demo-dbt-tlc demo-clean demo-build

demo-build:
	bash scripts/quickstart.sh build

demo demo-test demo-tlc demo-python demo-python-tlc demo-dbt demo-dbt-tlc: demo-build
	bash scripts/quickstart.sh $@

demo-clean:
	bash scripts/quickstart.sh clean
