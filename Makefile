.PHONY: demo demo-test demo-tlc demo-clean demo-build

demo-build:
	bash scripts/quickstart.sh build

demo demo-test demo-tlc: demo-build
	bash scripts/quickstart.sh $@

demo-clean:
	bash scripts/quickstart.sh clean
