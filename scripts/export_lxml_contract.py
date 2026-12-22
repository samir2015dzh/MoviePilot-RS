r"""
用真实的 lxml 导出 HTML 树形与 XPath 求值的契约，供 mp-lxml 逐条对拍。

必须用 Python 仓的虚拟环境运行，``--python-repo`` 只用来记录来源提交（lxml 版本由它的锁文件决定）：

    /path/to/MoviePilot/.venv/bin/python scripts/export_lxml_contract.py \
        --python-repo /path/to/MoviePilot [--out contracts/lxml] [--seed 1] [--count 400]

样本全部是合成的：固定样本覆盖自动闭合、隐含元素、实体、脚本与注释等规则，随机样本由固定种子生成。
加大 --count、换 --seed 并写到仓库外的目录，可做大规模比对（测试读环境变量 MP_LXML_CONTRACT）。
"""

import argparse
import json
import random
import subprocess
from pathlib import Path

from lxml import etree

HTML_CASES = [
    "", "  ", "text", "<!-- only -->", "<!-- c --><p>x</p>", "\ufeff<p>x</p>", "a<b", "a < b", "<", "</", "</>x", "</ x>y",
    "<table><tr><td>a<td>b<tr><td>c</table>", "<p>a<div>b</div>c", "<b>x</b>y", "<ul><li>a<li>b<ul><li>c</ul></ul>",
    "<table><div>x</div><tr><td>1</td></tr></table>", "<a href=1>x<a href=2>y</a>",
    "<head><title>t</title><script>a<b</script></head><body>x</body>z", "<noscript><p>x</p></noscript>", "<td>x</td>",
    "<form><form>x</form></form>", "</div>a</p>b", "<br/>x<img src=a>y<foo>z</foo>", "<b><p>x</b>y</p>",
    "<span>a</div>b</span>", "<table><tr><td><table><tr><td>i</table>o</table>", "<body class=a><body id=b>x</body>y</body>z",
    "<html lang=en><meta charset=x><link rel=y>x", "<html><body><a>1</a></body></html><a>2</a>tail",
    "<html><html a=1><head><head><title>x</title></head>y</html>z</html>w", "<div/>x<p/>y<body/>z",
    "a&nbsp;b&copy;&foo;&#50;&#x41;&#0;&#x80;&#xD800;&#x110000;&#99999999999;&#;&#x;&", "&notit;&not;&amp&ampx&AMP;&lt&gt;&quot",
    "<a href='?a=1&copy=2&amp;b=3&lt&ltx&notin;&not;'>x</a>", "&CounterClockwiseContourIntegral;&NotEqualTilde;&fjlig;",
    "a\x00b<p>c</p>", "a\r\nb\rc<p title='x\r\ny\rz\x00'>d\r", "<a href>x</a><a href=''>y</a><input checked disabled=x>",
    "<A HREF=1 href=2 b:c=3 x:y>q</A>", "<svg:g a>1</svg:g>", "<p a='1'b=2/c = 3 =4 d='<>'>x", "<p a=1/>x</p>", "<p a=/>x</p>",
    "<p a", "<p a=", "<p a='x", "<p>x</p a=1 b", "<p>x</p/>y", "<textarea><b>&amp;</b></textarea><title><b>&lt;q</title>x",
    "<plaintext><b>x</b></plaintext>", "<script><!-- <script> x </script> --></script>y", "<script>a</scripts></script >b",
    "<script><!-- a </script>b", "<script><!-- <script </script> </script> x", "<script>a--><!--b--></script>c", "<script>&amp;",
    "<style>a</style ><td>", "<style><!--</style>--></style>", "<iframe><p></iframe><xmp><p></xmp><noembed><b></noembed>",
    "<script/>x</script>y", "<title/>x</title>y", "<!DOCTYPE html><p>x", "<!DOCTYPE html PUBLIC '-//W3C//DTD' \"http://x>y\"><p>x",
    "<!doctype><p>", "<!DOCTYPE html SYSTEM 'a'b><p>", "<p><!DOCTYPE html>x", "<?xml version='1.0'?><p>x", "<p><?php echo 1 ?>x",
    "<!-->x-->y", "<!--->x-->y", "<!--a--!>b-->c", "<!--a--b---->c", "<!--a-", "<!--a--", "<!--a--!", "<!a>b", "<![CDATA[x]]>y",
    "<frameset><frame src=a></frameset>x", "<noframes>x</noframes>", "x<head><title>a</title></head>", "  <title>a</title>  <p>b",
    "<title>a</title>  b", "<html>  <head>  <meta a=1>  </head>  <body>  x", "<base href=x>y", "<p>a</p></body><p>b</html><p>c",
    "<select><option>a<option>b<optgroup><option>c</select>", "<dl><dt>a<dd>b<dt>c</dl>", "<h1>a<h2>b<p>c<h1>d",
    "<table><tr><th>a<th>b<tbody><tr><td>c<tfoot><tr><td>d<thead><tr><td>e</table>", "<font><td>x<font><center>y",
    "<table><tr><td><b>x<td>y</b></table>", "<td><div></td>x</div>y", "<div><table></div>x</table>y", "<li>a<ul><li>b</li></ul></li><li>c",
    "<中文>x</中文>", "<p 属性=值 a中=b>x", "<x" + "y" * 120 + " " + "a" * 110 + "=1>z", "<p>\x01\x0b\x0c x</p>", "<p>　 全角</p>",
    "<div>" * 300 + "deep", "<b>" * 254 + "x" + "</b>" * 100 + "y",
]

PAGE = """<html><head><title>站点</title></head><body><div id="outer" class="a stats b">
<table class="torrents" border=1><tr><td class="colhead"><img class="size" alt="size"></td><td>大小</td><td><a href="x"><img class="seeders" alt="seeders"></a></td></tr>
<tr><td>1.5 GB</td><td>12<br>GB</td><td><b><a href="u?id=1">3</a></b></td></tr>
<tr><td>2 GB</td><td> 7 </td><td><b><a href="u?id=2">14</a></b></td></tr></table>
<a href="userdetails.php?id=42"><b>用户</b> 名</a> tail <a href="messages.php">信箱</a>
<!-- 注释 --><ul><li>一<li class=active>二<span title="t1">x</span><li>三</ul>
<dl><dt> 上传 量 </dt><dd>10</dd><dt>下载</dt><dd>-2.50</dd></dl><script>var a = "x";</script><p>末尾 &nbsp;x</p></div></body></html>"""

XPATH_CASES = [
    "//td", "//tr/td[2]", "//tr[position()>1]/td[1]", "//table/tr", "//table/tbody/tr", "//tr[last()]/td[last()]/text()",
    "//tr[position()=1]/td[(img[@class='size'] and img[@alt='size']) or (text() = '大小')]/preceding-sibling::td",
    "//td[a/img[@class='seeders' and @alt='seeders']]/preceding-sibling::td", "count(//td)", "count(//tr) + 1 * 2 - 3 div 2 mod 4",
    "//a[contains(@href, 'userdetails') and contains(@href, '42')]//text()", "//a[contains(@href,'userdetails')]/@href",
    "//a[@href='messages.php']/..", "//li[contains(@class,'active')]/following-sibling::li", "//li[2]/preceding-sibling::*",
    "//li[not(@class)]", "//li[@class]/@class", "//li/@*", "//*[@id='outer']/table/tr/td/text()", "//@*[contains(., 't')]",
    "//div[contains(concat(' ', normalize-space(@class), ' '), ' stats ')]/dl/dt", "normalize-space(//dt[1])", "string(//dd[2])",
    "number(//dd[2]) * 2", "sum(//dd)", "//dd[. > 5]", "//dd[number(.) < 0]", "//dt[normalize-space()='上传 量']/following-sibling::dd[1]",
    "//text()[not(ancestor::script) and not(ancestor::table)]", "//b/ancestor::*[position() <= 2]", "//b/ancestor::*[1]",
    "(//td)[1]", "(//td)[last()]", "//td[1]", "//tr/td[position() = last()]//a", "//comment()", "//ul/node()", "//ul/child::node()[2]",
    "//a/following::text()", "//ul/preceding::a", "//ul/descendant-or-self::*", "//li/self::li[@class]", "//li | //dt | //li",
    "//li[span]", "//li[span/@title='t1']", "//span/../..", "//ul/li/text()", "//td[text()='大小']", "//td[text()!='大小']",
    "//td[br]/text()[2]", "//td[normalize-space(.)='7']", "//tr[td[2]='大小']", "local-name(//*[@id])", "name(//*[@id]/@id)",
    "concat('a', 1, true(), 1.50, 1 div 0, 0 div 0)", "substring('12345', 2, 3)", "substring('12345', 1.5, 2.6)", "substring('12345', 0)",
    "substring-before('a=b=c', '=')", "substring-after('a=b=c', '=')", "translate('abcabc', 'ab', 'x')", "string-length('中文a')",
    "starts-with('abc', 'ab')", "boolean(//none)", "not(//td)", "//none = ''", "//td != //dd", "//dd = 10", "1 = '1'", "true() = 'x'",
    "floor(-1.5)", "ceiling(-1.5)", "round(-1.5)", "round(2.5)", "-(-3)", "3 - 1", "//td/a/@href | //a/text()", "//script/text()",
    "//tr[1]//td[last()]", "//tr/td[2]/following-sibling::td//a/text()", "//p/text()", "/html/body/div/@id", "/", "//li[1 and not(span)]",
    "//li[last() - 1]", "//li[position() mod 2 = 1]", "//*[@border=1]", "//*[@id='outer']//tr[2]/td[position() > 1]", "id",
    "//td[contains(text(), '1')]", "//a[contains(.//text(), '名')]", ".//li", "./head", "body/div/ul/li", "*", "@lang", ".", "..",
    "//a[", "//a]", "foo(1)", "count()", "count(1)", "//a[contains(@href)]", "$x", "'a", "1 +", "//", "a b", "@", "//li::a", "1 | 2",
]

TAGS = ("a abbr address b big body br caption center col colgroup custom dd dir div dl dt em fieldset font form frame "
        "h1 h2 h3 head hr html i iframe img input label legend li link map menu meta noscript ol optgroup option p param pre q "
        "s script select small span strike strong style sub table tbody td textarea tfoot th thead title tr tt u ul").split()
COMMON = "a b br div font form li p span table tbody td th tr ul h1 center img".split()
TEXTS = ["x", " ", "\n", "中文", "1.5 GB", "&nbsp;", "&amp", "&copy;", "&#65;", "<", "&", "a&b", "\r\n", "--", ">", "'", '"']
ATTRS = [' class="a b"', " id=x", " href='?a=1&b=2'", " checked", ' title="&quot;t&quot;"', " /", " x=y/", "\n", ' a="1"b="2"', " ="]


def soup(rng: random.Random) -> str:
    """
    生成一段标签错乱的 HTML。
    """
    out = []
    for _ in range(rng.randint(3, 40)):
        tag = rng.choice(COMMON if rng.random() < 0.7 else TAGS)
        kind = rng.random()
        if kind < 0.42:
            out.append(f"<{tag}{''.join(rng.sample(ATTRS, rng.choice([0, 0, 0, 1, 2])))}{rng.choice(['>', '>', '>', '>', '/>'])}")
        elif kind < 0.68:
            out.append(f"</{tag}>")
        elif kind < 0.72:
            out.append(rng.choice(["<!-- c -->", "<!-->", "<!x>", "<?y?>", "<!--a--!>", "</ z>", "<!DOCTYPE html>"]))
        else:
            out.append(rng.choice(TEXTS))
    return "".join(out)


def dump(node: etree._Element, depth: int = 0) -> list[object]:
    """
    按文档顺序平铺子树：元素为 [深度, 名称, 属性]，文本为 [深度, 文本]，注释为 [深度, null, 文本]。
    """
    out: list[object] = []
    stack: list[tuple[int, object]] = [(depth, node)]
    while stack:
        level, item = stack.pop()
        if isinstance(item, str):
            out.append([level, item])
            continue
        if item.tag is etree.Comment:
            out.append([level, None, item.text or ""])
            continue
        out.append([level, item.tag, dict(item.attrib)])
        below: list[tuple[int, object]] = [(level + 1, item.text)] if item.text else []
        for child in item:
            below.append((level + 1, child))
            if child.tail:
                below.append((level + 1, child.tail))
        stack.extend(reversed(below))
    return out


def tree(text: str) -> object:
    """
    整份文档的树形；顶层可能有多个元素与注释，没有根元素时为 null。
    """
    root = etree.HTML(text)
    if root is None:
        return None
    nodes = [root]
    while nodes[0].getprevious() is not None:
        nodes.insert(0, nodes[0].getprevious())
    while nodes[-1].getnext() is not None:
        nodes.append(nodes[-1].getnext())
    return [line for node in nodes for line in dump(node)]


def value(result: object) -> object:
    """
    XPath 结果：节点写成 [类型, 名称, 字符串值]，标量原样；非有限数写成字符串。
    """
    if isinstance(result, bool):
        return {"boolean": result}
    if isinstance(result, float):
        return {"number": result if result - result == 0 else str(result)}
    if isinstance(result, str):
        return {"string": str(result)}
    nodes = []
    for node in result:
        if isinstance(node, etree._Element):
            nodes.append(["comment", node.text] if node.tag is etree.Comment else [node.tag, node.xpath("string(.)")])
        else:
            nodes.append(["@" + node.attrname if node.is_attribute else "", str(node)])
    return {"nodes": nodes}


def evaluate(root: etree._Element, expression: str) -> object:
    """
    对根元素求值；失败时只记失败。
    """
    try:
        return value(root.xpath(expression))
    except etree.XPathError:
        return {"error": True}


def main() -> None:
    """
    导出两份契约。
    """
    parser = argparse.ArgumentParser()
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--out", type=Path, default=Path(__file__).resolve().parent.parent / "contracts/lxml")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--count", type=int, default=400)
    args = parser.parse_args()
    rng = random.Random(args.seed)

    def git(*command: str) -> str:
        """
        读取 Python 仓的 git 信息。
        """
        return subprocess.run(["git", "-C", args.python_repo, *command], check=True, capture_output=True, text=True).stdout.strip()

    source = {
        "generator": "scripts/export_lxml_contract.py",
        "git": {"sha": git("rev-parse", "HEAD"), "dirty": bool(git("status", "--porcelain"))},
        "source": "lxml.etree.HTML / lxml.etree._Element.xpath",
        "lxml": ".".join(map(str, etree.LXML_VERSION[:3])),
        "libxml2": ".".join(map(str, etree.LIBXML_VERSION)),
    }
    samples = HTML_CASES + [PAGE] + [soup(rng) for _ in range(args.count)]
    html = [{"html": text, "tree": tree(text)} for text in samples]
    pages = [PAGE] + [text for text in (soup(rng) for _ in range(args.count // 20)) if etree.HTML(text) is not None]
    xpath = [{"html": page, "results": {e: evaluate(etree.HTML(page), e) for e in XPATH_CASES}} for page in pages]
    args.out.mkdir(parents=True, exist_ok=True)
    for name, cases in (("html", html), ("xpath", xpath)):
        rows = ",\n".join(json.dumps(case, ensure_ascii=False) for case in cases)
        text = json.dumps({"meta": source}, ensure_ascii=False)[:-1] + f', "cases": [\n{rows}\n]}}'
        (args.out / f"{name}.json").write_text(text + "\n", encoding="utf-8")
        print(name, len(cases))


if __name__ == "__main__":
    main()
