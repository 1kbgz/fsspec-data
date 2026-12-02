import pytest

from fsspec_data import FilterPlan


def test_plan_splits_nested_and_but_keeps_or_intact():
    null = {"op": "is_null", "column": "a"}
    membership = {"op": "in", "column": "b", "values": [1]}
    alternative = {"op": "or", "filters": [null, membership]}
    expression = {"op": "and", "filters": [null, {"op": "and", "filters": [membership, alternative]}]}
    plan = FilterPlan(expression, lambda expr: expr["op"] == "is_null")
    assert plan.accepted == null
    assert plan.residual == {"op": "and", "filters": [membership, alternative]}
    expression["filters"].clear()
    plan.accepted["column"] = "changed"
    assert plan.accepted == null
    assert FilterPlan(alternative, lambda expr: True).residual is None
    assert FilterPlan(alternative, lambda expr: False).accepted is None
    assert FilterPlan(None, lambda expr: pytest.fail("no filter to plan")).residual is None


def test_plan_preserves_empty_junctions_and_callback_errors():
    for op in ("and", "or"):
        expression = {"op": op, "filters": []}
        assert FilterPlan(expression, lambda expr: False).residual == expression

    def fail(expr):
        raise LookupError("backend configuration")

    with pytest.raises(LookupError, match="backend configuration"):
        FilterPlan({"op": "is_null", "column": "a"}, fail)
    with pytest.raises(ValueError):
        FilterPlan({"op": "invented"}, lambda expr: True)
